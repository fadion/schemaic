//! The app's absolutely-positioned popup overlays, all children of the workspace
//! root (so they position in window coords) and dismissed by the root pointer-down
//! handler: the connection switcher menu, the active-database menu, the schema
//! database-visibility / settings dropdowns, the schema right-click context menu,
//! the generic results-grid popup menu, the Find-Anywhere palette, and the editor
//! error modal. Each takes the `Ui` bundle and reads/writes its own overlay signal.

use std::borrow::Cow;
use std::collections::HashSet;
use std::rc::Rc;

use floem::AnyView;
use floem::event::EventListener;
use floem::keyboard::{Key, NamedKey};
use floem::prelude::*;
use floem::reactive::{Memo, create_effect, create_memo};

use schemaic_core::connection::Connection;
use schemaic_core::model::{ErrorModalContent, QueryState};
use schemaic_core::schema::{SchemaState, TableSource, db_visible};
use schemaic_core::skeleton::{delete_skeleton, insert_skeleton, update_skeleton};

use crate::consts::{chat_pad_h, chat_pad_v, db_menu_w};
use crate::i18n::tr;
use crate::widgets::{
    ACTION_TAB, ActionKind, CURSOR_MENU_GAP, MenuEntry, action_button, action_gap, autohide,
    box_menu_inset, cursor_menu_insets, first_enabled, focus_root, list_step_enabled,
    measure_text_px_at, menu_drawn_height, menu_inset, menu_item_style, menu_panel,
    menu_panel_width, modal_body_h, modal_footer, modal_pad_h, modal_title_owned, modal_w,
    panel_style, window_size,
};
use crate::{
    ActivityUi, Confirm, ConnNode, ConnUi, CtxKind, CtxMenu, DdlUi, LayoutUi, OverlayUi,
    PopupAnchor, RightPanel, SchemaUi, TabsUi, TxChoice, Ui, icons, right_panel_allowed,
    schema_panel_allowed, search_box, theme,
};

/// Width of the schema tree's context menu (its panel's `min_width`), which is
/// also what its placement flips against.
fn ctx_menu_w() -> f64 {
    theme::scaled(170.0)
}

/// How far left of its icon a SCHEMA dropdown opens, so the panel overlaps the
/// glyph it belongs to rather than starting beside it.
///
/// **Scaled, because both things it registers between are.** The glyph comes from
/// `icons::icon`, which `c2187aa` made scale from one choke point, and the panel's
/// width is a `scaled(…)`; a frozen offset between two growing boxes is not an
/// offset, it is a drift. At 160% a 154px-wide panel tucked by 30 lands its right
/// edge ~18px inside the icon rather than flush past it.
fn menu_icon_tuck() -> f64 {
    theme::scaled(30.0)
}

/// The activity panel's interval dropdown, at a fixed width so it can be
/// right-aligned to its icon exactly (a content-sized panel would have to be
/// measured first, and the four labels here are two characters each).
fn activity_menu_w() -> f64 {
    theme::scaled(96.0)
}

/// How close to a window edge an anchored menu may sit before it is pushed back.
/// Air between the panel and the window, so it grows with the panel.
fn menu_edge_pad() -> f64 {
    theme::scaled(4.0)
}

/// How far under its icon an anchored dropdown hangs, in px.
///
/// **Measured from the icon's padded box, not from the glyph inside it** — which
/// is what keeps the schema eye's menu and the schema gear's menu level with each
/// other even though a lens and a slider stack ink to different heights, and what
/// puts the activity clock's on the same line as both. Tuning it per icon by eye
/// was tried and is wrong for exactly that reason: the box is the control, the
/// glyph is only what is drawn in it.
const MENU_ICON_DROP: f64 = 3.0;

/// How far down the **window** the Find Anywhere palette hangs — a command
/// palette is anchored near the top rather than centred, so it reads as
/// something you summoned rather than something that interrupted you.
///
/// From the window's top edge, not its container's: `find_overlay` sits in the
/// modal layer, which starts `theme::header_h()` down, and that is subtracted
/// where the margin is set.
///
/// **Scaled, because the thing it is subtracted from is.** As a literal 80 against
/// a `header_h()` that grows, the gap under the title bar ran 48 / 40 / 28 / 16px
/// across the four scales — shrinking as everything around it grew, which is the
/// inversion no reader of the number would predict. It is not one of
/// `consts.rs`'s stated exceptions: not a hairline, not a shape, not measured
/// against the code font, and not a seed for a dragged size.
fn find_top() -> f64 {
    theme::scaled(80.0)
}

/// Is the active connection read-only? Every schema-editing menu entry asks,
/// because a write it can't perform is shown dimmed rather than hidden — a
/// missing item reads as "not supported", a dimmed one as "not here".
fn conn_read_only(connections: &RwSignal<Vec<Connection>>, active_conn: RwSignal<u64>) -> bool {
    connections.with_untracked(|cs| {
        schemaic_core::connection::read_only_of(cs, active_conn.get_untracked())
    })
}

/// The `Export ▸` submenu: one entry per
/// [`ExportFormat`](schemaic_core::export::ExportFormat), all six opening the
/// same modal.
///
/// **One builder for all three schema-tree nodes**, because the entry is the
/// same offer everywhere it appears and the three arms differ only in what they
/// hand the picker. Spelled out per arm, the six labels and their order would be
/// three lists to keep in step — and the order is
/// [`ExportFormat::ALL`](schemaic_core::export::ExportFormat::ALL)'s, the same
/// one the grid's Download menu lists, so a user meets the formats in one order
/// throughout the app.
///
/// `SQL` opens the dump — a single `.sql` file with its content and replay
/// options. The other five write one file per table into a folder. That split is
/// the modal's to make ([`crate::DumpTarget::writes_folder`]); this only says
/// which format was clicked.
///
/// Offered on a read-only connection, like the single entry it replaces: every
/// one of these reads the server and writes a local file.
fn export_submenu(
    dump: &crate::dump_view::DumpCtx,
    database: &str,
    schema: Option<&str>,
    preselect: Option<&str>,
) -> MenuEntry {
    // The one format that is a dump rather than rows written to files, and an
    // engine without one does not offer it (`dump::supports_dump`).
    let dialect = dump.edit_ctx().dialect;
    let children = schemaic_core::export::ExportFormat::ALL
        .iter()
        .filter(|&&format| {
            format != schemaic_core::export::ExportFormat::Sql
                || schemaic_core::dump::supports_dump(dialect)
        })
        .map(|&format| {
            // A `DumpCtx` per format rather than a whole `Ui` per format: four
            // `Copy` bundles and four `Rc`s against the root bundle's
            // thirty-six fields, six times over, every time this menu is
            // built.
            let (dump, db, ns, pre) = (
                dump.clone(),
                database.to_string(),
                schema.map(str::to_string),
                preselect.map(str::to_string),
            );
            MenuEntry::action(format.label(), move || {
                let ctx = dump.edit_ctx();
                crate::dump_view::open_dump(
                    &dump,
                    ctx.conn_id,
                    db.clone(),
                    ns.clone(),
                    pre.clone(),
                    ctx.dialect,
                    format,
                );
            })
        })
        .collect();
    MenuEntry::sub(tr!("tree-export"), children)
}

/// The **Create** submenu a database or namespace node offers: `Table` and
/// `View` on both engines, plus PostgreSQL's `Type` / `Domain` / `Sequence`.
///
/// One submenu rather than five siblings, because the flat form put five rows
/// that all began with the same verb into the middle of a menu whose every
/// other entry is about the node itself — on PostgreSQL, most of the menu. The
/// verb moves to the parent row and the labels become the nouns, which is the
/// shape `Colour` here and `Copy` on a table node already use.
///
/// The three PostgreSQL objects are **absent on MySQL**, which has none of them
/// — the same call `trigger_editor`'s form makes about what an engine can't
/// express: hide it, rather than offer it and fail at apply. That is also why
/// they are hidden where every other schema-editing entry is merely *dimmed* on
/// a read-only connection: a missing entry reads as "not supported", a dimmed
/// one as "not here", and here both readings are true of a different engine.
///
/// The parent row is never itself dimmed — a [`MenuEntry::Sub`] has no disabled
/// state — so on a read-only connection it opens onto entries that are all
/// dimmed, which is the same thing the flat form said with the group it dimmed.
/// `None` when the engine offers nothing to create at all, so the caller leaves
/// the row out rather than showing a submenu that opens onto nothing.
fn create_submenu(
    conn: ConnUi,
    schema_ui: SchemaUi,
    ddl: DdlUi,
    actions: &Rc<crate::SchemaActions>,
    database: &str,
    schema: Option<&str>,
    read_only: bool,
) -> Option<MenuEntry> {
    let dialect = crate::table_designer::edit_ctx(conn).dialect;
    let entries = create_children(dialect, read_only);
    if entries.is_empty() {
        return None;
    }
    let children = entries
        .into_iter()
        .map(|e| {
            // The whole `SchemaActions` and not the one fetch each arm wants:
            // `object_editor::open_for_new` routes by *kind* to whichever
            // editor owns it and takes the bundle both its fetches live on, so
            // naming them here would be two parameters of which exactly one is
            // ever used — the shape that entry already records.
            let (db, ns) = (database.to_string(), schema.map(str::to_string));
            let actions = actions.clone();
            MenuEntry::action(e.kind.label(), move || match e.kind {
                CreateKind::Table => {
                    crate::table_designer::open_for_new(conn, schema_ui, ddl, &db, ns.as_deref());
                }
                CreateKind::View => crate::view_editor::open_for_new(conn, ddl, &db, ns.as_deref()),
                CreateKind::Object(kind) => {
                    crate::object_editor::open_for_new(
                        conn,
                        schema_ui,
                        ddl,
                        &actions,
                        &db,
                        ns.as_deref(),
                        kind,
                    );
                }
                // A database is made *beside* this node, so it takes no database
                // — see `DatabaseTarget::database`. A namespace is made inside
                // the one the menu was raised on, and never inside `ns`: a
                // namespace does not nest.
                CreateKind::Database => crate::database_editor::open_for_new(
                    conn,
                    schema_ui,
                    ddl,
                    &actions.roles,
                    crate::ContainerKind::Database,
                    None,
                ),
                CreateKind::Schema => crate::database_editor::open_for_new(
                    conn,
                    schema_ui,
                    ddl,
                    &actions.roles,
                    crate::ContainerKind::Schema,
                    Some(&db),
                ),
                // Into the database the menu was raised on, never into `ns`:
                // an extension belongs to the database.
                CreateKind::Extension => crate::database_editor::open_for_extension(
                    conn,
                    schema_ui,
                    ddl,
                    &actions.extensions,
                    &db,
                ),
            })
            .disabled(e.disabled)
        })
        .collect();
    Some(MenuEntry::sub(tr!("tree-create"), children))
}

/// Which of the per-object entries the schema tree's table/view menu offers **at
/// all** — as opposed to offering dimmed.
///
/// The distinction is the one [`create_children`] already draws: a **missing**
/// entry reads as "not supported", a **dimmed** one as "not here". For `import`
/// and `truncate` the first is what's true of a view, so a view's menu simply
/// doesn't carry them; a read-only connection or a schema that hasn't loaded
/// still dims, because there the action is real and merely unavailable.
///
/// Separate from the menu builder so the rule can be asserted at all — the
/// builder needs a `Ui` — and because two of the six are **not uniform**
/// (`triggers` and `refresh_view`), which is exactly the kind of thing a later
/// edit flattens.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct ObjectEntries {
    pub import: bool,
    pub triggers: bool,
    pub truncate: bool,
    /// Whether **Edit table** / **Edit view** is offered — false on an engine
    /// this build can't emit schema DDL for.
    pub edit: bool,
    /// Whether **Refresh view** is offered. Only a materialized view has stored
    /// rows to rebuild, and only one engine has a materialized view — so this is
    /// the narrowest entry in the struct and the only one that is false for a
    /// plain view *and* for a table.
    ///
    /// **Named for the whole label, not for `Refresh`.** The menu's other
    /// `Refresh` re-introspects the database into the tree and sits three groups
    /// above this one; a field that dropped the disambiguating word is an
    /// invitation to wire the read entry to it, which would put a server write
    /// where the eye expects a reload.
    pub refresh_view: bool,
    /// Whether **Drop** is offered — asked of the statement the entry would
    /// really build ([`object_drop_change`]), so the gate and the action cannot
    /// be about two different changes.
    pub drop: bool,
}

/// The database a server-wide view opened from the tree's connection reads:
/// the focused tab's, **only when that tab is on `active_conn`**
/// ([`schemaic_core::tabsel::scoped_database`]), and none otherwise, so the
/// view asks for one.
///
/// Performance and Users are opened from the selected connection, and the
/// focused tab routinely sits on another: they took `active_db` as it was, so
/// a tab on *dev* bound to `shop` opened Performance on *prod*'s `shop` —
/// and offered *Drop* and *Create index* against it. The gear's entries, the
/// tree's blank-space menu and the palette all resolve through this one.
pub(crate) fn focused_database_on(tabs_ui: &TabsUi, active_conn: u64) -> Option<String> {
    let tab = tabs_ui.tabs.with_untracked(|v| {
        v.iter()
            .find(|t| t.id == tabs_ui.active.get_untracked())
            .map(|t| (t.conn_id.get_untracked(), t.database.get_untracked()))
    });
    schemaic_core::tabsel::scoped_database(tab, active_conn, None)
}

/// The target the schema tree's **Drop database** runs against: server-level,
/// where `DdlRunner::Server` wants the database the run must *avoid* — the one
/// being dropped. It carried none, so on PostgreSQL the maintenance
/// connection tried the connection's configured database first, which is
/// the one being dropped, and the server refused to drop the currently open
/// database (S1-L1-01).
pub(crate) fn drop_database_target(
    ctx: &crate::table_designer::EditCtx,
    name: &str,
) -> crate::ddl_preview::PlanTarget {
    crate::ddl_preview::PlanTarget {
        conn_id: ctx.conn_id,
        database: name.to_string(),
        dialect: ctx.dialect,
        read_only: ctx.read_only,
    }
}

/// The change a table-menu **Drop** makes of the object under the cursor —
/// [`schemaic_core::stats::drop_change`], where why a sequence is a
/// `DropTable` is said.
pub(crate) fn object_drop_change(
    shape: schemaic_core::schema::TableShape,
    materialized: bool,
) -> schemaic_core::ddl::Change {
    schemaic_core::stats::drop_change(shape, materialized)
}

/// Whether a standalone object's row (a type, domain, sequence, routine or
/// event) offers **Drop** at all — asked of the set [`schemaic_core::ddl::drop_item`]
/// would build for it, which is the set the entry opens.
pub(crate) fn object_drop_offered(
    item: &schemaic_core::schema::ObjectItem,
    dialect: schemaic_core::intel::SqlDialect,
) -> bool {
    // Non-empty as well as expressible: an empty set is a preview saying "no
    // changes", an entry that can only ever lead nowhere.
    let cs = schemaic_core::ddl::drop_item(item, dialect);
    !cs.changes.is_empty()
        && cs
            .changes
            .iter()
            .all(|c| schemaic_core::ddl::supports_change(dialect, c))
}

/// See [`ObjectEntries`]. `materialized` is only meaningful on PostgreSQL, which
/// is the only engine that has one.
///
/// **`shape`, not `is_view`.** A MariaDB sequence is neither a table nor a view,
/// and a two-answer parameter had to sort it onto one side: as "not a view" it
/// was offered Import, Truncate and *Edit table* over eight internal counter
/// columns whose every `ALTER TABLE` the server refuses; as "a view" it would
/// have been offered triggers, *Refresh* and *Edit view* instead. Three states,
/// so a caller has to say which it means.
pub(crate) fn object_entries(
    shape: schemaic_core::schema::TableShape,
    dialect: schemaic_core::intel::SqlDialect,
    materialized: bool,
) -> ObjectEntries {
    use schemaic_core::schema::TableShape;
    let is_view = shape == TableShape::View;
    let is_table = shape == TableShape::Table;
    // Three questions that every engine now answers yes to, each for its own
    // reason — SQLite designs a table by rebuilding it, edits a view by dropping
    // and re-creating it, and edits a trigger now that its `CREATE` text can be
    // read back into the model. They stay separate capabilities: what differs
    // between engines is no longer *whether* an editor opens but what each one
    // offers, which is the form's business rather than this menu's.
    let edits_views = schemaic_core::ddl::supports_view_editing(dialect);
    let edits_triggers = schemaic_core::ddl::supports_trigger_editing(dialect);
    ObjectEntries {
        // A view is not insertable, and owns no rows to delete. Neither is a
        // sequence: its one row *is* the counter. And an engine whose import
        // is not written yet has no entry at all (`import::supports_import`).
        import: is_table && schemaic_core::import::supports_import(dialect),
        // **Gated on the capability, like every sibling here.** It was the one
        // entry in this struct that wasn't, and Truncate is the entry that can
        // least afford it: on an engine with no arm for it, the menu offered a
        // red enabled item, asked "Delete all ~4.2m rows in orders?", and then
        // opened a preview whose script was empty and whose Apply was inert —
        // an irreversible question for something that was never going to happen.
        truncate: is_table
            && schemaic_core::ddl::supports_change(
                dialect,
                &schemaic_core::ddl::Change::TruncateTable,
            ),
        // **A view really does carry triggers on three of the four engines** —
        // `INSTEAD OF` lives on PostgreSQL, SQL Server and SQLite, where it is
        // the only way a view is written to at all — so this is not simply
        // `!is_view`. MySQL is the one that takes no trigger on a view
        // (`ddl::supports_view_triggers`). A *materialized*
        // view is excluded even on PostgreSQL: the server refuses outright
        // (`relation "mv" cannot have triggers`), which is the same call
        // `is_editable_view` makes.
        // A **sequence** takes none on any engine, and it reaches this arm as
        // "not a view" — which is how it came to be offered them.
        triggers: edits_triggers
            && (is_table
                || (is_view
                    && schemaic_core::ddl::supports_view_triggers(dialect)
                    && !materialized)),
        // A table's designer, or a view's editor — the entry reads "Edit table"
        // or "Edit view" and they are not the same capability. The table half was
        // a literal `true`, left behind when the predicate it used to ask was
        // deleted; `supports_table_design` is that question restated as the one
        // the designer actually needs answered.
        edit: match shape {
            TableShape::View => edits_views,
            TableShape::Table => schemaic_core::ddl::supports_table_design(dialect),
            // There is no sequence editor, and the table designer emits the
            // `ALTER TABLE` the server refuses on one — so no entry at all,
            // rather than one that opens a form leading nowhere.
            //
            // Nor a foreign-table editor. PostgreSQL takes `ALTER TABLE` on one
            // for its columns, but refuses its keys and indexes (`cannot create
            // index on relation`, measured on 16) and the designer has no field
            // for its server or options — a form that is half refusals. Like
            // Import and Truncate above, it is not a table for these entries:
            // the wrapper may be read-only and `TRUNCATE` is the wrapper's to
            // allow (`file_fdw` refuses it).
            TableShape::Sequence | TableShape::ForeignTable => false,
        },
        // **The one entry that is about the view's rows rather than its
        // definition.** A plain view stores nothing, so there is nothing to
        // rebuild; a table stores its rows but they are not the output of a
        // query. Gated on the capability as well as on `materialized` — the
        // flag can only be set by an engine that has the object, but this menu
        // asks what can be *emitted*, the same pairing Truncate makes.
        refresh_view: is_view
            && materialized
            && schemaic_core::ddl::supports_change(
                dialect,
                &schemaic_core::ddl::Change::RefreshView {
                    concurrently: false,
                },
            ),
        // **Gated like Truncate, and for Truncate's reason.** It was the last
        // entry here that asked nothing, so on SQL Server — no emitter yet — it
        // was a red enabled item that asked "This can't be undone" of a change
        // that could only end in the runner's refusal.
        drop: schemaic_core::ddl::supports_change(
            dialect,
            &object_drop_change(shape, materialized),
        ),
    }
}

/// What a **column** row's context menu offers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct FieldEntries {
    /// Whether **Edit column** is offered — it opens the designer, so it needs
    /// the whole schema-editing emitter, not just a statement for one drop.
    pub edit: bool,
    pub drop: bool,
}

/// What a **key / index** row's context menu offers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct KeyEntries {
    /// Whether the edit entry is offered — **Edit index**, **Edit foreign key**
    /// or **Edit primary key**, named for whichever the row is. Same designer as
    /// [`FieldEntries::edit`], opened on the section that holds the key (see
    /// [`schemaic_core::ddl::TableDraft::find_key`]).
    pub edit: bool,
    pub drop_foreign_key: bool,
    pub drop_index: bool,
}

/// See [`FieldEntries`]. Separate from the menu builder for the reason
/// [`object_entries`] is: so the rule can be asserted without a `Ui`.
///
/// The two questions really are different, which is why this asks twice.
/// **Edit** opens the designer, so it asks whether this engine can design a table
/// at all (`ddl::supports_table_design` — every engine can, SQLite by rebuilding
/// the table around a retype or a constraint). **Drop** is a shortcut with no
/// draft behind it, so it needs a statement for that one change, which is a
/// narrower thing to ask (`ddl::supports_change`).
/// `shape` because **a view's columns are not the view's to edit**, and a
/// MariaDB sequence's are its counter rather than columns at all. The tree
/// renders a column row under a view exactly as it does under a table — the flag
/// only picks a different glyph — so without this the menu offers Edit column
/// and a red Drop for something that has neither, opens the *table* designer on
/// the view, and the refusal arrives from the server (`… is not BASE TABLE`, and
/// on SQLite a `DROP TABLE` on a view) rather than from the menu. It is the same
/// question [`object_entries`] one level up already asks.
pub(crate) fn field_entries(
    dialect: schemaic_core::intel::SqlDialect,
    shape: schemaic_core::schema::TableShape,
) -> FieldEntries {
    let is_table = shape == schemaic_core::schema::TableShape::Table;
    FieldEntries {
        edit: is_table && schemaic_core::ddl::supports_table_design(dialect),
        // The predicate reads the *shape* of the change, not its names — a
        // dropped column is expressible or not whatever it is called.
        drop: is_table
            && schemaic_core::ddl::supports_change(
                dialect,
                &schemaic_core::ddl::Change::DropColumn {
                    name: String::new(),
                    type_name: String::new(),
                },
            ),
    }
}

/// See [`KeyEntries`]. `constraint` is the constraint an index backs, when it
/// backs one — SQLite can't drop those, because they are part of the table
/// definition rather than objects of their own.
///
/// `shape` for the reason [`field_entries`] takes it: neither a view nor a
/// sequence has keys or indexes of its own, and every route out of these
/// entries is the table designer.
pub(crate) fn key_entries(
    dialect: schemaic_core::intel::SqlDialect,
    constraint: Option<&str>,
    shape: schemaic_core::schema::TableShape,
) -> KeyEntries {
    use schemaic_core::ddl::{Change, supports_change, supports_table_design};
    let is_table = shape == schemaic_core::schema::TableShape::Table;
    KeyEntries {
        // The designer, which reaches what these shortcuts can't: dropping a
        // foreign key on SQLite is a rebuild, and the draft is what has one.
        edit: is_table && supports_table_design(dialect),
        drop_foreign_key: is_table
            && supports_change(
                dialect,
                &Change::DropForeignKey {
                    name: String::new(),
                },
            ),
        drop_index: is_table
            && supports_change(
                dialect,
                // A capability probe, not a plan: `unique` decides only what the
                // preview *says*, so `false` here asks the same question.
                &Change::DropIndex {
                    name: String::new(),
                    constraint: constraint.map(str::to_string),
                    unique: false,
                    remade: false,
                },
            ),
    }
}

/// What a Create entry makes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CreateKind {
    Table,
    View,
    Object(schemaic_core::ddl::ObjectKind),
    /// A whole database. **The one entry here that does not make a child of the
    /// node the menu was raised on** — it makes a sibling of the database, or on
    /// a namespace node something two levels up. It is offered anyway, from both
    /// nodes and identically, because the alternative is a per-node rule about
    /// which containers a given row may make, and the label already says exactly
    /// what it makes. The SCHEMA gear carries the same entry for the case where
    /// the tree has no row worth right-clicking.
    Database,
    /// A namespace inside the database the menu was raised on — PostgreSQL's
    /// alone (`ddl::supports_namespace_editing`).
    Schema,
    /// A PostgreSQL extension, installed into the database the menu was raised
    /// on (`ddl::supports_extensions`) — the picker, not the object editor.
    Extension,
}

impl CreateKind {
    /// The entry's label under `Create ▸`: the noun, the verb being the
    /// parent row's. Drawn from the kind rather than stored beside it, so the
    /// entry carries no text a test or a route could key on.
    pub(crate) fn label(self) -> String {
        use schemaic_core::ddl::ObjectKind;
        match self {
            CreateKind::Table => tr!("tree-create-table"),
            CreateKind::View => tr!("tree-create-view"),
            CreateKind::Object(ObjectKind::Enum) => tr!("tree-create-type"),
            CreateKind::Object(ObjectKind::Domain) => tr!("tree-create-domain"),
            CreateKind::Object(ObjectKind::Sequence) => tr!("tree-create-sequence"),
            CreateKind::Object(ObjectKind::Synonym) => tr!("tree-create-synonym"),
            CreateKind::Object(ObjectKind::AliasType) => tr!("tree-create-alias-type"),
            CreateKind::Object(ObjectKind::XmlSchemaCollection) => {
                tr!("tree-create-xml-schema-collection")
            }
            CreateKind::Object(ObjectKind::Function) => tr!("tree-create-function"),
            CreateKind::Object(ObjectKind::Procedure) => tr!("tree-create-procedure"),
            CreateKind::Object(ObjectKind::Event) => tr!("tree-create-event"),
            // No Create entry makes any other kind; the kind's own word is the
            // honest fallback rather than a blank row.
            CreateKind::Object(kind) => crate::i18n::object_kind(kind),
            CreateKind::Extension => tr!("tree-create-extension"),
            CreateKind::Database => tr!("tree-create-database"),
            CreateKind::Schema => tr!("tree-create-schema"),
        }
    }
}

/// One Create entry as data: what it opens, and whether it is inert. Its label
/// is [`CreateKind::label`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct CreateEntry {
    pub kind: CreateKind,
    pub disabled: bool,
}

/// Which Create entries exist, and which are inert.
///
/// Two gates, and neither could be asserted while it lived inside a menu
/// builder that needs a `Ui`: **which entries exist** (the three PostgreSQL
/// objects are absent on MySQL, which has none of them) and **which are
/// disabled** (all of them, on a read-only connection). The second is a live
/// DDL path if it ever drifts.
///
/// The engine gate hides rather than dims, unlike everything else here: a
/// missing entry reads as "not supported" and a dimmed one as "not here", and
/// hiding is the same call `trigger_editor`'s per-engine form makes about what
/// an engine can't express.
pub(crate) fn create_children(
    dialect: schemaic_core::intel::SqlDialect,
    read_only: bool,
) -> Vec<CreateEntry> {
    use schemaic_core::ddl::ObjectKind;
    // A table asks for the one statement a new table's designer emits — it was a
    // literal "every engine can create a table" until SQL Server arrived without
    // an emitter. A view is a separate capability — see
    // `ddl::supports_view_editing` — and is absent rather than dimmed where the
    // emitter would write a statement the engine has no form of.
    let mut out = Vec::new();
    if schemaic_core::ddl::supports_change(
        dialect,
        &schemaic_core::ddl::Change::CreateTable(Box::default()),
    ) {
        out.push(CreateEntry {
            kind: CreateKind::Table,
            disabled: read_only,
        });
    }
    if schemaic_core::ddl::supports_view_editing(dialect) {
        out.push(CreateEntry {
            kind: CreateKind::View,
            disabled: read_only,
        });
    }
    // The standalone objects, each asked of the plan its blank form raises
    // (`ddl::supports_object_creation`) — PostgreSQL's types, domains and
    // sequences, SQL Server's sequences, synonyms, alias types and XML schema
    // collections. A capability, where this was a `dialect == Postgres`
    // literal: SQL Server's kinds would have needed a second one beside it.
    out.extend(
        [
            ObjectKind::Enum,
            ObjectKind::Domain,
            ObjectKind::Sequence,
            ObjectKind::Synonym,
            ObjectKind::AliasType,
            ObjectKind::XmlSchemaCollection,
        ]
        .into_iter()
        .filter(|kind| schemaic_core::ddl::supports_object_creation(dialect, *kind))
        .map(|kind| CreateEntry {
            kind: CreateKind::Object(kind),
            disabled: read_only,
        }),
    );
    // Stored routines, on the engines that have them. A **capability**, not an
    // engine test — SQLite has no `CREATE PROCEDURE` and no catalogue of one,
    // so the entries are absent there rather than dimmed, which is the same call
    // the view entry above makes. Asked per kind: DuckDB's macros are
    // functions, and it has no procedure.
    out.extend(
        [ObjectKind::Function, ObjectKind::Procedure]
            .into_iter()
            .filter(|kind| schemaic_core::ddl::supports_object_creation(dialect, *kind))
            .map(|kind| CreateEntry {
                kind: CreateKind::Object(kind),
                disabled: read_only,
            }),
    );
    // Scheduled events, on the one engine that has them. A **capability**, not
    // an engine test, and absent rather than dimmed where the engine has no
    // `CREATE EVENT` at all — the same call the view and routine entries make.
    if schemaic_core::ddl::supports_event_editing(dialect) {
        out.push(CreateEntry {
            kind: CreateKind::Object(ObjectKind::Event),
            disabled: read_only,
        });
    }
    // An extension, on the one engine that has them — the database's own, so
    // after everything that lives in a namespace and before the containers.
    if schemaic_core::ddl::supports_extensions(dialect) {
        out.push(CreateEntry {
            kind: CreateKind::Extension,
            disabled: read_only,
        });
    }
    // **The containers, last.** Everything above makes something *inside* the
    // node the menu was raised on; these two make the node's own kind or the one
    // above it, so they sit at the end rather than interleaved with the objects.
    //
    // Two capabilities, not one, and this is the pair that makes the distinction
    // visible: on MySQL `Database` is offered and `Schema` is not, because there
    // `CREATE SCHEMA` is a synonym for `CREATE DATABASE` and an entry named for
    // the smaller thing would quietly make the larger one.
    if schemaic_core::ddl::supports_database_editing(dialect) {
        out.push(CreateEntry {
            kind: CreateKind::Database,
            disabled: read_only,
        });
    }
    if schemaic_core::ddl::supports_namespace_editing(dialect) {
        out.push(CreateEntry {
            kind: CreateKind::Schema,
            disabled: read_only,
        });
    }
    out
}

// ===== moved from lib.rs (overlays) =====
pub(crate) fn conn_menu_overlay(
    conn: ConnUi,
    switch: Rc<dyn Fn(u64)>,
    select_conn: Rc<dyn Fn(u64)>,
) -> impl IntoView {
    let open = conn.conn_menu_open;
    let connections = conn.connections;
    let active_conn = conn.active_conn;
    let manage_open = conn.manage_open;

    dyn_container(
        move || open.get(),
        move |is_open| {
            if !is_open {
                return empty().into_any();
            }
            let switch = switch.clone();
            let select_conn = select_conn.clone();

            // Rows as `connection::listed_rows` lays them out — the order and
            // headings Manage Connections shows too.
            let list = dyn_stack(
                move || connections.with(|cs| schemaic_core::connection::listed_rows(cs)),
                |r: &schemaic_core::connection::ListedRow| r.clone(),
                move |row| {
                    use schemaic_core::connection::ListedRow;
                    let id = match row {
                        ListedRow::Folder(name) => {
                            return crate::connection_form::folder_heading(name).into_any();
                        }
                        ListedRow::Connection(id) => id,
                    };
                    let Some(c) = connections
                        .with_untracked(|cs| schemaic_core::connection::by_id(cs, id).cloned())
                    else {
                        return empty().into_any();
                    };
                    let switch = switch.clone();
                    // Leading identity dot in a fixed 14px slot — this
                    // connection's own colour, the same one on the switcher's
                    // outline and its tabs. It used to carry health, but only
                    // the active connection is ever checked, so every other row
                    // was neutral and the dot really only marked "this is the
                    // current one" — which the row's own highlight already says.
                    //
                    // The connection's own colour is genuinely static; only
                    // the *fallback* is themable, and `unwrap_or_else` calls
                    // it here rather than in the style closure — so a
                    // colourless connection kept the outgoing theme's dim for
                    // as long as the panel stood. A colour function handed to
                    // a combinator reads like the correct `fn() -> Color`
                    // idiom and is not one: the combinator invokes what a
                    // menu builder merely stores.
                    let hex = c.color.as_deref().and_then(theme::parse_hex);
                    let dot = container(
                        icons::icon(icons::DOT, 6.0)
                            .style(move |s| s.color(hex.unwrap_or_else(theme::text_dim))),
                    )
                    .style(|s| {
                        s.width(theme::scaled(14.0))
                            .flex_shrink(0.0_f32)
                            .items_center()
                            .justify_center()
                    });
                    // **The three numbers here are one measurement** — 15 name
                    // characters, 22 endpoint characters, and the 400px panel
                    // below — so none of them moves alone.
                    //
                    // The panel holds *both caps at once plus the gap between
                    // them*, which is the case that decides it: either limit
                    // alone leaves room to spare, and a maxed name beside a maxed
                    // endpoint is what closed the 20px spacer to nothing.
                    //
                    // **Bounding both halves is what keeps the menu at 400**, and
                    // the panel's own width never did: it is a `min_width`, so a
                    // row wider than it simply widens the panel. Only the name
                    // was capped, and a local `127.0.0.1:3306` never reached the
                    // edge — so the row looked correct until a hosted endpoint
                    // arrived. `pg-1a2b3c4d-example1-f00d.b.aivencloud.com:12345`
                    // is 48 characters: it pushed the whole menu out past the
                    // panel, and clipped the port off the right of it.
                    //
                    // So the width is not the thing to tune when the menu looks
                    // too wide — a menu wider than 400 is a row that outgrew its
                    // cap, and the cap is what moves.
                    let name = schemaic_core::connection::elide_name(
                        &c.name,
                        crate::consts::CONN_NAME_CHARS,
                    );
                    // Elided from the *host*, never the port: two services on one
                    // provider share the whole host but the leading id, and
                    // differ in the port.
                    let endpoint = schemaic_core::connection::elide_endpoint(&c.endpoint(), 22);
                    // **The full name and endpoint, on hover**, when either was
                    // cut. Two connections sharing a 15-character prefix are
                    // otherwise indistinguishable here and in the header — the
                    // two places a connection is chosen — and this is the row
                    // that chooses one. `None` when nothing was elided — and
                    // through `tip_when`, which is the only thing that makes that
                    // mean "no tooltip": this was an empty `String` handed to a
                    // bare `tooltip()`, and every ordinary row drew a small empty
                    // bordered box on hover, as the header's switcher once did.
                    let tip = match (name != c.name, endpoint != c.endpoint()) {
                        (false, false) => None,
                        _ => Some(format!(
                            "{}
{}",
                            c.name,
                            c.endpoint()
                        )),
                    };
                    let row = h_stack((
                        dot,
                        // Name in the connection-list text colour; the dot carries status.
                        text(name).style(|s| s.color(theme::conn_list_text())),
                        empty().style(|s| s.flex_grow(1.0_f32).min_width(20.0)),
                        text(endpoint)
                            .style(|s| s.color(theme::text_faint()).font_size(theme::font_label())),
                    ))
                    // **`menu_item_style` goes on the row, ahead of `.tooltip`,
                    // and the tooltip is widened to match.** `tooltip()` is not a
                    // decorator: it mints its own `ViewId` and re-parents the row
                    // under it, so a style chained *after* it lands on that
                    // wrapper and the row itself keeps `width: auto`. The row
                    // then sized to its own content, the spacer above never saw
                    // free space to take, and each endpoint sat 20px past its own
                    // name at a different offset per row.
                    //
                    // It reads as a *panel* bug and is not one: the hover
                    // background is part of `menu_item_style` too, so it was on
                    // the full-width wrapper and every row highlighted edge to
                    // edge — the one cue that would have said the row was narrow.
                    // The panel's `min_width` is a red herring for the same
                    // reason; taffy right-aligns under it perfectly well. This is
                    // the only menu in the app whose rows carry a tooltip, which
                    // is why it is the only one that had this.
                    .style(menu_item_style)
                    .style(|s| s.padding_vert(theme::scaled(8.0)));
                    crate::widgets::tip_when(row, move || tip.clone())
                        .on_click_stop(move |_| {
                            (switch)(id);
                            open.set(false);
                        })
                        // The wrapper `tooltip()` inserted, given the width the row
                        // resolves its own `width_full` against.
                        .style(|s| s.width_full())
                        .into_any()
                },
            )
            .style(|s| s.flex_col());

            // Icon + label share the row's 8px gap (label sits 8px from the icon).
            let manage = h_stack((
                icons::icon(icons::SETTINGS, 16.0).style(|s| s.color(theme::accent())),
                text(tr!("conn-menu-manage")).style(|s| s.color(theme::accent())),
            ))
            .on_click_stop(move |_| {
                (select_conn)(active_conn.get_untracked());
                manage_open.set(true);
                open.set(false);
            })
            .style(menu_item_style)
            .style(|s| s.padding_vert(theme::scaled(8.0)));

            // **Only the connections scroll** (GitHub #21): the panel caps at the
            // room under the switcher, and the list shrinks inside that cap while
            // *Manage Connections* keeps its row — the way out of a long list
            // must not be the thing scrolled out of sight. `shift_hscroll`, as
            // every scroll here: a long name pans on Shift+wheel too.
            let list = crate::widgets::shift_hscroll(list.style(|s| s.min_width_full()))
                .style(|s| s.flex_shrink(1.0_f32).min_height(0.0).width_full());
            let panel = v_stack((
                list,
                empty().style(|s| {
                    s.width_full()
                        .height(1.0)
                        .flex_shrink(0.0_f32)
                        .background(theme::border())
                }),
                manage.style(|s| s.flex_shrink(0.0_f32)),
            ))
            .on_click_stop(|_| {})
            // **The panel absorbs its own pointer-downs**, or the root's
            // dismissal closes this menu on the way *down* and the row's
            // `Click` — delivered on the way up, and only to a view that still
            // exists — never fires: the switcher opened and no connection could
            // be chosen. The `on_click_stop` above is not this. It stops a
            // different event, one that arrives too late.
            //
            // The panel needed nothing here while the root's dismissal was five
            // hand-written flags with this menu deliberately left off the list;
            // routing that through `MenuFlags::close_except(None)` widened it to
            // all seven and put this menu on the hook. Bare `|_| {}`, not
            // `menu_trigger_press`: this is a panel, so `keyboard_nav` must
            // survive a click inside it.
            .on_event_stop(EventListener::PointerDown, |_| {})
            .style(|s| {
                let cap = crate::widgets::room_below(theme::header_h() - theme::scaled(4.0));
                let s = if cap > 0.0 { s.max_height(cap) } else { s };
                panel_style(s)
                    .background(theme::bg_chrome())
                    // Paired with the name and endpoint limits above — see the
                    // note there. None of the three moves without the others,
                    // and this one is a floor rather than a cap: the limits are
                    // what stop a row pushing past it.
                    .min_width(theme::scaled(400.0))
                    .padding_vert(theme::scaled(6.0))
                    .margin_left(theme::scaled(36.0))
                    // 3px below the switcher button (which sits ~HEADER_H-7 down).
                    // Both terms of that derivation scale, so this one does too.
                    .margin_top(theme::header_h() - theme::scaled(4.0))
                    // Match the switcher button's size (the shell sets this, but
                    // overlays are siblings of the shell and don't inherit it).
                    .font_size(theme::font_title())
            });

            // Transparent full-window layer: click outside the panel or Escape closes.
            // The click goes on a sibling behind the panel — see
            // `widgets::dismiss_layer` for why it must not be on the focus root.
            focus_root(stack((
                crate::widgets::dismiss_layer(move || open.set(false)),
                panel,
            )))
            .on_key_down(
                Key::Named(NamedKey::Escape),
                |_| true,
                move |_| open.set(false),
            )
            .style(|s| s.size_full().flex_col().items_start().justify_start())
            .into_any()
        },
    )
    .style(move |s| {
        if open.get() {
            s.absolute().inset(0.0)
        } else {
            s
        }
    })
}

// The active-database menu, opened from the QUERY toolbar's DB selector. Lists
// the connection's databases (reactive), highlights the active one in the accent
// colour, and switches the active tab's database on click. Same look as the
// connection menu; right-aligned under the trigger via `active_db_anchor`.
pub(crate) fn active_db_menu_overlay(
    tabs_ui: TabsUi,
    schema: SchemaUi,
    set_db: Rc<dyn Fn(String)>,
) -> impl IntoView {
    let open = tabs_ui.active_db_menu_open;
    let db_nodes = schema.db_nodes;
    let active_db = tabs_ui.active_db;
    let anchor = tabs_ui.active_db_anchor;
    let hidden = schema.hidden_dbs;

    // What this menu offers is what the SCHEMA tree shows — `schema::db_visible`,
    // the one predicate every list of databases asks. The eye hides a database
    // from *sight*, and a picker that still offers it is a way back to something
    // the user deliberately put away.
    let offered = move || {
        hidden.with(|h| {
            db_nodes.with(|ns| {
                ns.iter()
                    .filter(|n| db_visible(h, &n.database))
                    .cloned()
                    .collect::<Vec<_>>()
            })
        })
    };
    // …and "is there anything to offer" is that same list, not the raw node
    // count: hiding every database has to close this menu exactly as having none
    // does, or the flag below survives with no panel to answer it.
    let any_offered =
        move || hidden.with(|h| db_nodes.with(|ns| ns.iter().any(|n| db_visible(h, &n.database))));

    // **One predicate, read by the panel and by the layer it sits on.** Two
    // spellings of "is this menu showing" is what froze the app: the content said
    // `open && databases`, the style below said `open` alone, so clicking the
    // selector on a connection with nothing to list built no panel and no
    // dismiss layer — and still stretched this container over the whole window
    // (`inset(0.0)`). An absolute, transparent, handler-less sheet on top of
    // everything swallows every click, including the one on the selector that
    // would close it and the Escape handler that never mounted. The window
    // renders perfectly and answers nothing; the only way out is killing the
    // process, which is what a user had to do.
    let showing = move || open.get() && any_offered();
    // A flag no panel answers is also a flag nothing can clear, so it must not
    // survive: the databases can go away *while* the menu is open (a switch, a
    // failed reload, the eye hiding the last one) and `open` would sit `true`
    // until some later load repopulated the list and popped a menu nobody asked
    // for.
    create_effect(move |_| {
        if !any_offered() && open.get_untracked() {
            open.set(false);
        }
    });

    dyn_container(
        // Same rule as the schema eye: nothing to offer, no dropdown.
        showing,
        move |is_open| {
            if !is_open {
                return empty().into_any();
            }
            let set_db = set_db.clone();
            let list = dyn_stack(
                offered,
                |n: &ConnNode| n.id,
                move |n| {
                    let name = n.database.clone();
                    let name_active = name.clone();
                    let set_db = set_db.clone();
                    text(name.clone())
                        .on_click_stop(move |_| {
                            (set_db)(name.clone());
                            open.set(false);
                        })
                        .style(menu_item_style)
                        // Re-apply colour after `menu_item_style` (which sets the
                        // base text colour) so the active database stays accented.
                        .style(move |s| {
                            if active_db.get().as_deref() == Some(name_active.as_str()) {
                                s.color(theme::accent())
                            } else {
                                s
                            }
                        })
                },
            )
            // `min_width_full`: the scroll lays its child out at content width,
            // and the rows' hover would stop short of the panel's edge — see
            // `widgets::menu_stack`.
            .style(|s| s.flex_col().min_width_full());

            // **Scrolls past the room below the trigger** (GitHub #21): a
            // connection with many databases ran this list off the bottom of
            // the window, the ones below the fold unreachable. `shift_hscroll`,
            // so a name wider than the panel pans on Shift+wheel as well as on
            // a horizontal wheel, as every other scroll in the app does.
            let panel = crate::widgets::shift_hscroll(list)
                .on_click_stop(|_| {})
                // Same absorb, same reason as the connection menu's panel: the
                // root's dismissal now covers this menu too, and without this it
                // tore the panel down on the press, so the row's `Click` never
                // landed and the selector could not switch database.
                .on_event_stop(EventListener::PointerDown, |_| {})
                .style(move |s| {
                    let a = anchor.get();
                    let cap = crate::widgets::room_below(a.y);
                    let s = if cap > 0.0 { s.max_height(cap) } else { s };
                    panel_style(s)
                        .background(theme::bg_chrome())
                        .width(db_menu_w())
                        .padding_vert(theme::scaled(6.0))
                        // Right edge aligns to the trigger's right edge. `a.y` is the
                        // button *box* bottom, which sits 3px below the chevron (the
                        // trigger's `padding_vert(3)`) — so anchoring flush here puts the
                        // popup ~3px under the glyph, matching the schema eye/settings menus.
                        .margin_left((a.x - db_menu_w()).max(0.0))
                        .margin_top(a.y)
                        .font_size(theme::font_title())
                });

            focus_root(stack((
                crate::widgets::dismiss_layer(move || open.set(false)),
                panel,
            )))
            .on_key_down(
                Key::Named(NamedKey::Escape),
                |_| true,
                move |_| open.set(false),
            )
            .style(|s| s.size_full().flex_col().items_start().justify_start())
            .into_any()
        },
    )
    // `showing`, not `open` — see above. The window-wide sheet exists only when
    // there is a panel on it to dismiss.
    .style(move |s| {
        if showing() {
            s.absolute().inset(0.0)
        } else {
            s
        }
    })
}

// The database-visibility dropdown (opened by the SCHEMA gear): every database
// with a check — green if visible, dim if hidden. Clicking a row toggles it and
// leaves the menu open (so several can be flipped at once). Same style as the
// connection menu, positioned 3px below the gear.
pub(crate) fn db_visibility_overlay(schema: SchemaUi, toggle: Rc<dyn Fn(String)>) -> impl IntoView {
    let open = schema.db_menu_open;
    let anchor = schema.db_menu_anchor;
    let db_nodes = schema.db_nodes;
    let hidden = schema.hidden_dbs;

    // Same flag hygiene as the active-database menu: a panel that cannot render
    // must not leave its flag set, or a later load pops a menu nobody asked for.
    // (This one is anchored to the eye rather than stretched over the window, so
    // it never swallowed the app the way that one did.)
    //
    // **`open` is read tracked**, so a flag set while the list is empty is
    // cleared on the spot rather than waiting for the list to change. Read
    // untracked, this effect's only dependency was `db_nodes`: the click never
    // re-ran it, and when the databases finally arrived `is_empty()` was false
    // so it did nothing — while the panel's own predicate had just become true
    // and the dropdown opened by itself, which is the outcome this exists to
    // prevent.
    create_effect(move |_| {
        if db_nodes.with(|n| n.is_empty()) && open.get() {
            open.set(false);
        }
    });

    dyn_container(
        // Nothing to list → no panel. An empty dropdown is worse than none: it
        // reads as a broken menu rather than "this connection has no databases"
        // (true on a dead connection, and on a live one with nothing to show).
        move || open.get() && !db_nodes.with(|n| n.is_empty()),
        move |is_open| {
            if !is_open {
                return empty().into_any();
            }
            let toggle = toggle.clone();
            let list = dyn_stack(
                move || db_nodes.get(),
                |c: &ConnNode| c.id,
                move |c| {
                    let db = c.database.clone();
                    let db_toggle = db.clone();
                    let db_state = db.clone();
                    let toggle = toggle.clone();
                    // No check icon — the row text itself carries the state:
                    // shown (enabled) is `db_toggle_on`, hidden (disabled) is dim.
                    text(c.name.clone())
                        .on_click_stop(move |_| (toggle)(db_toggle.clone()))
                        .style(menu_item_style)
                        .style(move |s| {
                            let c = if hidden.with(|h| h.contains(&db_state)) {
                                theme::db_toggle_off()
                            } else {
                                theme::db_toggle_on()
                            };
                            s.color(c).padding_vert(theme::scaled(8.0))
                        })
                },
            )
            .style(|s| s.flex_col());

            // Just the panel (no full-window catcher — that would block a click
            // on the gear from switching menus). Dismissal is via the root-level
            // pointer-down handler; the panel absorbs its own pointer-downs so it
            // isn't closed while flipping items.
            //
            // Scrolls past the room under the gear (GitHub #21), as the QUERY
            // toolbar's database selector does: a server with many databases ran
            // this list off the bottom of the window. `shift_hscroll` for the
            // horizontal axis, as every scroll here.
            let list = crate::widgets::shift_hscroll(list.style(|s| s.min_width_full()))
                .style(|s| s.flex_shrink(1.0_f32).min_height(0.0).width_full());
            focus_root(v_stack((list,)))
                .on_key_down(
                    Key::Named(NamedKey::Escape),
                    |_| true,
                    move |_| open.set(false),
                )
                .on_event_stop(EventListener::PointerDown, |_| {})
                .style(move |s| {
                    let cap = crate::widgets::room_below(anchor.get().y + MENU_ICON_DROP);
                    let s = if cap > 0.0 { s.max_height(cap) } else { s };
                    panel_style(s)
                        .background(theme::bg_chrome())
                        .min_width(theme::scaled(170.0))
                        .padding_vert(theme::scaled(6.0))
                        .font_size(theme::font_title())
                })
                .into_any()
        },
    )
    // Hung off the SCHEMA eye's own box, tucked 30px left of it so it overlaps the
    // icon like the other dropdowns.
    .style(move |s| {
        if open.get() {
            let a = anchor.get();
            s.absolute()
                .inset_left((a.x - menu_icon_tuck()).max(0.0))
                .inset_top(a.y + MENU_ICON_DROP)
        } else {
            s
        }
    })
}

/// The Server Activity panel's poll-interval dropdown (opened by the clock).
///
/// Same chrome and the same anchoring machinery as the schema tree's eye menu,
/// with one difference that is the whole reason it isn't a copy: **this one is
/// right-aligned**. The schema panel sits against the window's left edge, so its
/// menus can hang leftward off an icon and never meet an edge; the activity panel
/// is against the *right* edge, where a left-aligned menu tucked 30px outward
/// would open past the window and be clipped. So the anchor publishes the icon's
/// bottom-**right** corner, the panel's right edge is laid against it, and the
/// result is clamped into the window on both sides — the edge detection is the
/// clamp, not a special case.
pub(crate) fn activity_menu_overlay(
    activity: ActivityUi,
    layout: LayoutUi,
    set_interval: Rc<dyn Fn(u64)>,
) -> impl IntoView {
    let open = activity.menu_open;
    let anchor = activity.menu_anchor;
    let interval = activity.interval;
    let right_panel = layout.right_panel;

    // A menu whose panel has gone (the user closed it, or switched to AI) must
    // not be left showing over another panel. Same flag hygiene as the two schema
    // dropdowns.
    create_effect(move |_| {
        if right_panel.get() != RightPanel::Activity && open.get_untracked() {
            open.set(false);
        }
    });

    dyn_container(
        move || open.get(),
        move |is_open| {
            if !is_open {
                return empty().into_any();
            }
            let set_interval = set_interval.clone();
            let current = interval.get_untracked();
            let rows = schemaic_core::activity::POLL_INTERVALS
                .iter()
                .map(|&secs| {
                    let set = set_interval.clone();
                    text(crate::i18n::poll_interval(secs))
                        .on_click_stop(move |_| {
                            (set)(secs);
                            open.set(false);
                        })
                        .style(menu_item_style)
                        .style(move |s| {
                            // The chosen one in the accent, like every other
                            // single-choice menu in the app.
                            let c = if secs == current {
                                theme::accent()
                            } else {
                                theme::text()
                            };
                            s.color(c).padding_vert(theme::scaled(6.0))
                        })
                        .into_any()
                })
                .collect::<Vec<_>>();
            focus_root(v_stack((
                floem::views::stack_from_iter(rows).style(|s| s.flex_col().width_full()),
            )))
            .on_key_down(
                Key::Named(NamedKey::Escape),
                |_| true,
                move |_| open.set(false),
            )
            // The panel absorbs its own pointer-downs so the root dismissal
            // doesn't close it out from under the click that is choosing a row.
            .on_event_stop(EventListener::PointerDown, |_| {})
            .style(|s| {
                panel_style(s)
                    .background(theme::bg_chrome())
                    .width(activity_menu_w())
                    .padding_vert(theme::scaled(6.0))
                    .font_size(theme::font_title())
            })
            .into_any()
        },
    )
    .style(move |s| {
        if !open.get() {
            return s;
        }
        let a = anchor.get();
        let win_w = crate::widgets::window_size().get().0;
        // Right edge against the icon's, tucked outward by the same amount the
        // schema menus tuck inward so the panel overlaps its own icon; then
        // clamped so neither edge leaves the window.
        let left = (a.x + menu_icon_tuck() - activity_menu_w())
            .min(win_w - activity_menu_w() - menu_edge_pad())
            .max(menu_edge_pad());
        s.absolute()
            .inset_left(left)
            .inset_top(a.y + MENU_ICON_DROP)
    })
}

/// What a SCHEMA-gear entry does.
///
/// A discriminant rather than the label, for [`crate::schema_tree::BlankKind`]'s
/// reason: routing on the string with a catch-all arm makes a sixth entry render
/// as a row that does nothing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum GearKind {
    Refresh,
    CollapseAll,
    Users,
    ServerVariables,
    Performance,
    CreateDatabase,
    ShowTableSizes,
}

impl GearKind {
    /// Is this entry inert, given the connection's state **right now**?
    ///
    /// **Separate from [`gear_entries`] because the two questions have
    /// different lifetimes.** Which rows exist is settled when the menu opens —
    /// the engine's capabilities and whether a connection is saved cannot
    /// change under a standing menu. Whether a row *acts* cannot be: the health
    /// poll writes `ConnStatus::Disconnected` with no user interaction at all,
    /// and the gear menu is deliberately not rebuilt while it stands. Frozen
    /// into a per-row `bool` at build time, `Create database` and `Users and
    /// privileges` stayed lit on a server that had since stopped — `Create
    /// database` opened the form, previewed a real `CREATE DATABASE` and failed
    /// at Apply with the connect error the header was already showing, which is
    /// verbatim the outcome their own comments say the dim exists to prevent.
    ///
    /// `read_only` is not the live half — it only changes on a status-bar
    /// click, and that press dismisses the menu — but it is asked here too so
    /// there is one answer per row rather than two half-fresh ones.
    pub(crate) fn disabled_when(self, read_only: bool, down: bool) -> bool {
        match self {
            // Never dimmed: a down connection is the one most worth re-reading,
            // and collapsing the tree or toggling a column needs no server.
            GearKind::Refresh | GearKind::CollapseAll | GearKind::ShowTableSizes => false,
            // Dimmed on down but not on read-only: browsing accounts writes
            // nothing, so the read-only refusal that guards `Create database`
            // would answer a question this action does not ask.
            GearKind::Users => down,
            // The same question as the browser above it: a read, of a server
            // that has to be reachable to answer.
            GearKind::ServerVariables => down,
            // A read of the server's statistics; its index *Create* and *Drop*
            // go through the DDL preview, which carries the read-only refusal.
            GearKind::Performance => down,
            GearKind::CreateDatabase => read_only || down,
        }
    }

    /// The row's label — the context menu's message where the two menus
    /// share an action, so they cannot word it two ways.
    pub(crate) fn label(self) -> String {
        match self {
            GearKind::Refresh => tr!("tree-refresh"),
            GearKind::CollapseAll => tr!("tree-collapse-all"),
            GearKind::Users => tr!("tree-users"),
            GearKind::ServerVariables => tr!("tree-server-variables"),
            GearKind::Performance => tr!("tree-performance"),
            GearKind::CreateDatabase => tr!("tree-new-database"),
            GearKind::ShowTableSizes => tr!("tree-show-table-sizes"),
        }
    }
}

/// One SCHEMA-gear entry as data: what it does, and whether it is inert. Its
/// label is [`GearKind::label`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct GearEntry {
    pub kind: GearKind,
    pub disabled: bool,
}

/// Which entries the SCHEMA gear's menu has, and which are inert.
///
/// **Split out for the reason its sibling was.** The gear and the tree's
/// blank space are two homes for the same four actions, and
/// `schema_tree::blank_space_entries` got this treatment after an ordering
/// inversion that no test could see — while this menu, which has *more* gates
/// (two of its then five entries were conditional and two of those
/// conditionally dimmed),
/// stayed a 130-line inline builder in a file whose test module could not reach
/// it. The gates are the part worth asserting: `Create database` ends at a live
/// `run_ddl`, and `Users and privileges` opens a browser on a connection that
/// may be down.
///
/// **The two menus deliberately do not agree entry for entry** — the gear also
/// carries `Collapse all` and the size toggle, which are about the panel rather
/// than the server — so this is a second list rather than a call to the first.
/// What they must agree on is the *gating*, which is why both ask the same
/// capabilities: `users::supports_users` and `ddl::supports_database_editing`.
pub(crate) fn gear_entries(
    dialect: schemaic_core::intel::SqlDialect,
    connection_exists: bool,
    read_only: bool,
    down: bool,
) -> Vec<GearEntry> {
    let mut out = vec![
        // Never dimmed: a down connection is the one most worth re-reading, and
        // collapsing the tree needs no server at all.
        GearEntry {
            kind: GearKind::Refresh,
            disabled: false,
        },
        GearEntry {
            kind: GearKind::CollapseAll,
            disabled: false,
        },
    ];
    // Absent where the engine has no accounts (SQLite) and with no saved
    // connection. **Dimmed on a down connection but not on a read-only one**:
    // browsing accounts writes nothing, so the read-only refusal that guards
    // `Create database` would answer a question this action does not ask.
    if connection_exists && schemaic_core::users::supports_users(dialect) {
        out.push(GearEntry {
            kind: GearKind::Users,
            disabled: GearKind::Users.disabled_when(read_only, down),
        });
    }
    // Beside the browser, and gated the same way: a read of the server, so a
    // down connection dims it and a read-only one does not. Every engine has
    // settings to show — SQLite's are its PRAGMAs — but the capability is
    // asked anyway, so a fifth engine answers it rather than inheriting a row.
    if connection_exists && schemaic_core::server_vars::supports_server_vars(dialect) {
        out.push(GearEntry {
            kind: GearKind::ServerVariables,
            disabled: GearKind::ServerVariables.disabled_when(read_only, down),
        });
    }
    // Beside the settings, and gated the same way. Every engine has something
    // to show — SQLite its index health and `dbstat` sizes, with no statement
    // statistics, which the view says — so the row asks for a connection only.
    if connection_exists {
        out.push(GearEntry {
            kind: GearKind::Performance,
            disabled: GearKind::Performance.disabled_when(read_only, down),
        });
    }
    // Dimmed on read-only *and* on down, for the reason
    // `schema_tree::blank_space_entries` states: the form would open, preview
    // real SQL and fail at Apply with a connect error the header already showed.
    if connection_exists && schemaic_core::ddl::supports_database_editing(dialect) {
        out.push(GearEntry {
            kind: GearKind::CreateDatabase,
            disabled: GearKind::CreateDatabase.disabled_when(read_only, down),
        });
    }
    out.push(GearEntry {
        kind: GearKind::ShowTableSizes,
        disabled: false,
    });
    out
}

// The SCHEMA settings dropdown (opened by the gear): Refresh, Collapse all, and
// the size-column toggle. Same style as the other dropdowns, dropped 3px below
// the gear.
/// The SCHEMA gear's menu.
///
/// Takes `SchemaActions` whole rather than its four closures one by one, which
/// is `create_submenu`'s case and the gate's own "take the child bundle, which
/// is what those bundles are for": every action this menu can run —
/// `refresh_schema`, `collapse_all`, `toggle_table_sizes`, and the `roles`
/// fetch the Create-database door ends in — lives on that one bundle, and
/// naming all four pushed the signature past clippy's argument limit, which is
/// the same judgement stated by a lint.
pub(crate) fn schema_settings_overlay(
    conn: ConnUi,
    schema: SchemaUi,
    ddl: DdlUi,
    tabs_ui: TabsUi,
    overlay: OverlayUi,
    actions: Rc<crate::SchemaActions>,
) -> impl IntoView {
    let refresh = actions.refresh_schema.clone();
    let collapse_all = actions.collapse_all.clone();
    let toggle_sizes = actions.toggle_table_sizes.clone();
    let roles = actions.roles.clone();
    let open = schema.schema_menu_open;
    let anchor = schema.schema_menu_anchor;
    let sizes_on = schema.table_sizes;

    dyn_container(
        move || open.get(),
        move |is_open| {
            if !is_open {
                return empty().into_any();
            }
            let refresh = refresh.clone();
            let collapse_all = collapse_all.clone();
            let toggle_sizes = toggle_sizes.clone();
            let roles = roles.clone();
            // **Read here, inside the builder, and once for every gate below.**
            // Which rows this menu has depends on the active connection, and
            // the menu is rebuilt on each open — so hoisting this to where
            // `conn` is bound would freeze the capability set at the first
            // open. (`ConnUi` is `Copy`, so nothing but the read moved when
            // this function stopped taking the root bundle; the placement is
            // the part that matters.)
            let ctx = crate::table_designer::edit_ctx(conn);
            let down = conn.conn_status.get_untracked().is_down();
            let read_only = conn_read_only(&conn.connections, conn.active_conn);
            // **Which rows, in which order, and which are inert is data** — see
            // `gear_entries`. This builder turns each entry into a row and
            // nothing else, so the gates are asserted in a test rather than
            // read off a 130-line view.
            let items: Vec<floem::AnyView> = gear_entries(ctx.dialect, ctx.exists, read_only, down)
                .into_iter()
                .map(|e| {
                    let refresh = refresh.clone();
                    let collapse_all = collapse_all.clone();
                    let toggle_sizes = toggle_sizes.clone();
                    let roles = roles.clone();
                    let kind = e.kind;
                    // **Asked live, not captured.** `e.disabled` was resolved
                    // when the menu was built, and this menu stays open — see
                    // `GearKind::disabled_when`. The style closure below
                    // already tracks (that is how the size toggle's label
                    // updates in place), so reading `conn_status` inside it is
                    // what makes the dim arrive without the menu being
                    // reopened.
                    let conn_status = conn.conn_status;
                    let connections = conn.connections;
                    let active_conn = conn.active_conn;
                    let live_disabled = move || {
                        kind.disabled_when(
                            conn_read_only(&connections, active_conn),
                            conn_status.get().is_down(),
                        )
                    };
                    container(text(kind.label()).style(move |s| {
                        let disabled = live_disabled();
                        // **The size toggle's label carries its state, the
                        // way the eye menu's rows do** — `db_toggle_on` when
                        // the column is showing. No check glyph: it would
                        // need a reserved 13px gutter that reads as an empty
                        // box on every other row of this menu.
                        //
                        // Off is plain `text()`, not the eye menu's faded
                        // `db_toggle_off`: there, dim means *this database
                        // is hidden*, a state with a consequence; here off
                        // is the resting state of a view mode, and dimming
                        // it would make an ordinary row look disabled.
                        if disabled || (kind == GearKind::ShowTableSizes && !sizes_on.get()) {
                            if disabled {
                                return s.color(theme::text_faint());
                            }
                            return s.color(theme::text());
                        }
                        if kind == GearKind::ShowTableSizes {
                            s.color(theme::db_toggle_on())
                        } else {
                            s.color(theme::text())
                        }
                    }))
                    .on_click_stop(move |_| {
                        // The toggle is the one entry that leaves the menu
                        // up — it is a view mode the user may flick twice.
                        if kind != GearKind::ShowTableSizes {
                            open.set(false);
                        }
                        // Re-asked, for the same reason the style closure is:
                        // the connection may have dropped since the menu was
                        // built, and a dimmed row that still acts is worse
                        // than one that never dimmed.
                        if kind.disabled_when(
                            conn_read_only(&connections, active_conn),
                            conn_status.get_untracked().is_down(),
                        ) {
                            return;
                        }
                        match kind {
                            GearKind::Refresh => (refresh)(),
                            GearKind::CollapseAll => (collapse_all)(),
                            GearKind::ShowTableSizes => (toggle_sizes)(),
                            // The database is the active tab's, because that
                            // is the one PostgreSQL's schema and table
                            // privileges can be read from — see
                            // `users_view::open_for_server`.
                            GearKind::Users => {
                                let active = conn.active_conn.get_untracked();
                                let database = focused_database_on(&tabs_ui, active);
                                crate::users_view::open_for_server(
                                    conn,
                                    overlay,
                                    active,
                                    database.as_deref(),
                                );
                            }
                            GearKind::ServerVariables => {
                                crate::server_vars_view::open_for_active(conn, overlay);
                            }
                            GearKind::Performance => crate::perf_view::open_for_active(
                                conn,
                                overlay,
                                focused_database_on(&tabs_ui, conn.active_conn.get_untracked()),
                            ),
                            // The read-only refusal is inside `open_for_new`,
                            // so every home of this action is guarded by
                            // construction — see it for why the guard moved
                            // off the four call sites.
                            GearKind::CreateDatabase => crate::database_editor::open_for_new(
                                conn,
                                schema,
                                ddl,
                                &roles,
                                crate::ContainerKind::Database,
                                None,
                            ),
                        }
                    })
                    .style(menu_item_style)
                    .style(|s| s.padding_vert(theme::scaled(8.0)))
                    .into_any()
                })
                .collect();

            focus_root(v_stack_from_iter(items))
                .on_key_down(
                    Key::Named(NamedKey::Escape),
                    |_| true,
                    move |_| open.set(false),
                )
                .on_event_stop(EventListener::PointerDown, |_| {})
                .style(|s| {
                    panel_style(s)
                        .background(theme::bg_chrome())
                        .min_width(theme::scaled(150.0))
                        .padding_vert(theme::scaled(6.0))
                        .font_size(theme::font_title())
                })
                .into_any()
        },
    )
    // Hung off the SCHEMA gear's own box, same tuck as the eye's menu.
    .style(move |s| {
        if open.get() {
            let a = anchor.get();
            s.absolute()
                .inset_left((a.x - menu_icon_tuck()).max(0.0))
                .inset_top(a.y + MENU_ICON_DROP)
        } else {
            s
        }
    })
}

// The schema right-click menu, anchored 3px below-right of the click. Rows vary
// by target kind; every kind ends with an "AI explain" row (sparkles + prompt).
// Same styling as the other dropdowns.
pub(crate) fn context_menu_overlay(ui: Ui) -> impl IntoView {
    let ctx = ui.overlay.context_menu;
    let erd = ui.overlay.erd;
    let last_mouse = ui.overlay.last_mouse;
    let toggle_hidden = ui.schema_actions.toggle_db_hidden.clone();
    let open_table = ui.tab_actions.open_table.clone();
    let open_table_new = ui.tab_actions.open_table_new.clone();
    let tabs = ui.tabs_ui.tabs;
    let active_conn = ui.conn.active_conn;
    let open_query = ui.tab_actions.open_query.clone();
    let open_db_cli = ui.tab_actions.open_db_cli.clone();
    let backup_db = ui.tab_actions.backup_db.clone();
    let restore_db = ui.tab_actions.restore_db.clone();
    let open_monitor = ui.tab_actions.open_monitor.clone();
    let refresh_db = ui.schema_actions.refresh_db.clone();
    let collapse_db = ui.schema_actions.collapse_db.clone();
    let ai_send = ui.ai_actions.send.clone();
    let ai_enabled = ui.ai.enabled;
    let right_panel = ui.layout.right_panel;
    // `Stored` handles: every `update` below saves by construction.
    let db_colors = ui.db_colors;
    let table_colors = ui.table_colors;
    let db_favorites = ui.db_favorites;
    let db_nodes = ui.schema.db_nodes;
    let connections = ui.conn.connections;
    let import_ui = ui.clone();
    // Built once for the whole menu rather than per `Export ▸` submenu: the
    // three targets that offer one (database, namespace, table) each hand it
    // the same ctx, and each of its six formats clones that instead of a `Ui`.
    let dump_ctx =
        crate::dump_view::DumpCtx::new(ui.dump, ui.script, ui.conn, ui.overlay, &ui.schema_actions);

    // The entries for one target, built on demand. It is a closure rather than the
    // body of the `dyn_container` because the *placement* needs them too: how far
    // down the menu may open depends on how many rows it has, and that varies from
    // 4 to 14 by target kind. Called twice per open (once to place, once to
    // render), which is a dozen `Rc` clones.
    //
    // ── The order every arm below follows ─────────────────────────────────────
    // One skeleton, and each menu is a subsequence of it, so the same action is
    // in the same place whatever the row is:
    //
    //   1. Open        — what a double-click would have done
    //   2. Read        — Copy name, Copy qualified name, then what the node can
    //                    show you (Properties, ER diagram, Generate DDL),
    //                    closing with Refresh
    //   3. Tree state  — Favourite, Colour, Hide: the row, not the object
    //   4. Write       — Create / Edit / Import / Triggers, with the entries
    //                    that can't be taken back **last** inside the group and
    //                    coloured `theme::error`
    //   5. AI explain  — appended to every menu, outside the `match`
    //
    // Group 4's rule is the load-bearing one: Drop is always the last thing in
    // its menu, so the row the cursor lands on after a right-click is never the
    // irreversible one. The key/index menu used to open straight onto `Drop
    // index`, and the column menu's `Drop` was the same colour as `Edit column`
    // above it.
    let build: Rc<dyn Fn(CtxMenu) -> Vec<MenuEntry>> = Rc::new(move |menu: CtxMenu| {
        {
            // Clipboard action for a string.
            let copy = |s: String| {
                move || {
                    let _ = floem::Clipboard::set_contents(s.clone());
                }
            };
            let mut entries: Vec<MenuEntry> = Vec::new();
            match menu.kind.clone() {
                CtxKind::Database { ddl } => {
                    // ── Open ──────────────────────────────────────────────────
                    let ocli = open_db_cli.clone();
                    let dbn = menu.name.clone();
                    // **Read-only gates the launch**, the same as the terminal
                    // panel's own icon and for the same reason: the client this
                    // opens is a full write session carrying the connection's
                    // password, on a connection where the app refuses a grid
                    // commit and refuses *Kill session*. See the terminal
                    // panel's `db_cli_btn`.
                    entries.push(
                        MenuEntry::action(tr!("tree-open-in-cli"), move || {
                            (ocli)(Some(dbn.clone()))
                        })
                        .disabled(conn_read_only(&connections, active_conn)),
                    );
                    entries.push(MenuEntry::Separator);
                    // ── Read: clipboard, then what the node can show you, then
                    // the two that only rearrange the tree under it ───────────
                    entries.push(MenuEntry::action(
                        tr!("tree-copy-name"),
                        copy(menu.name.clone()),
                    ));
                    // The namespace script's database-level analog, and absent
                    // for the same reason it is: a schema that hasn't loaded has
                    // no script to give, and an entry that copies "" is worse
                    // than no entry.
                    if !ddl.is_empty() {
                        let oq = open_query.clone();
                        // This node *is* the database, so that is what the script
                        // is for — a `CREATE TABLE` script opened against another
                        // database is one Ctrl+Enter from building the tables
                        // somewhere else entirely.
                        let db = menu.name.clone();
                        entries.push(MenuEntry::action(tr!("tree-generate-ddl"), move || {
                            let _ = floem::Clipboard::set_contents(ddl.clone());
                            (oq)(ddl.clone(), Some(db.clone()));
                        }));
                    }
                    // ER diagram of the whole database (every related table).
                    let edb = menu.name.clone();
                    entries.push(MenuEntry::action(tr!("tree-er-diagram"), move || {
                        erd.set(Some(crate::ErdTarget {
                            conn_id: active_conn.get_untracked(),
                            database: edb.clone(),
                            seed: schemaic_core::erd::DiagramSeed::Database,
                        }));
                    }));
                    // Compare this database against another. Beside the ER
                    // diagram because both are whole-database readings rather
                    // than edits, and this one writes nothing itself — it hands
                    // a plan to the DDL preview, where Apply and the write
                    // guard already live.
                    {
                        let ui = ui.clone();
                        let cdb = menu.name.clone();
                        entries.push(MenuEntry::action(tr!("tree-compare-with"), move || {
                            crate::compare_view::open_compare(
                                ui.overlay,
                                active_conn.get_untracked(),
                                &cdb,
                                None,
                            );
                        }));
                    }
                    let rf = refresh_db.clone();
                    let dn = menu.name.clone();
                    entries.push(MenuEntry::action(tr!("tree-refresh"), move || {
                        (rf)(dn.clone())
                    }));
                    let cd = collapse_db.clone();
                    let cn = menu.name.clone();
                    entries.push(MenuEntry::action(tr!("tree-collapse-all"), move || {
                        (cd)(cn.clone())
                    }));
                    // ── How this database *looks* in the tree ─────────────────
                    // Its own group: colour, favourite and hide change nothing
                    // about the database, only about the row standing for it —
                    // and Hide, which takes the row away, used to sit second
                    // from the top with the harmless entries.
                    entries.push(MenuEntry::Separator);
                    // Set colour: preset swatches + Clear, stored per (active
                    // connection, database) and shown as a dot on the DB node,
                    // active-DB selector, and this database's query tabs.
                    let db_name = menu.name.clone();
                    let mut swatches: Vec<MenuEntry> = crate::CONN_COLOR_PRESETS
                        .iter()
                        .map(|(name, hex, cfn)| {
                            let dbc = db_colors;
                            let db = db_name.clone();
                            let hex = hex.to_string();
                            MenuEntry::action_icon(name(), (icons::DOT, *cfn), move || {
                                let cid = active_conn.get_untracked();
                                dbc.update(|r| {
                                    schemaic_core::db_color::upsert(r, cid, &db, Some(hex.clone()))
                                });
                            })
                        })
                        .collect();
                    swatches.push(MenuEntry::Separator);
                    {
                        let dbc = db_colors;
                        let db = db_name.clone();
                        swatches.push(MenuEntry::action(tr!("tree-colour-none"), move || {
                            let cid = active_conn.get_untracked();
                            dbc.update(|r| schemaic_core::db_color::upsert(r, cid, &db, None));
                        }));
                    }
                    // Favourite / unfavourite: a favourited database gets a gold star
                    // and sorts to the top of the tree (oldest favorite highest).
                    // `with_untracked`, not `get_untracked`: the predicate only
                    // borrows the rules, and `get` clones the whole
                    // `Vec<FavoriteRule>` — a `String` per rule — to answer it.
                    // Every other reader of the three small stores spells it
                    // this way, including the two `db_color` writers a dozen
                    // lines below in this same closure.
                    let fav_now = db_favorites.with_untracked(|rules| {
                        schemaic_core::favorite::is_favorite(
                            rules,
                            active_conn.get_untracked(),
                            &menu.name,
                        )
                    });
                    {
                        let dbf = db_favorites;
                        let db = menu.name.clone();
                        let label = if fav_now {
                            tr!("tree-unfavourite")
                        } else {
                            tr!("tree-favourite")
                        };
                        entries.push(MenuEntry::action(label, move || {
                            let cid = active_conn.get_untracked();
                            dbf.update(|r| {
                                schemaic_core::favorite::toggle(r, cid, &db);
                            });
                        }));
                    }
                    entries.push(MenuEntry::sub(tr!("tree-colour"), swatches));
                    let th = toggle_hidden.clone();
                    let n = menu.name.clone();
                    entries.push(MenuEntry::action(tr!("tree-hide"), move || (th)(n.clone())));
                    // ── Write ─────────────────────────────────────────────────
                    // ── The whole-database group: Import, Export, Create ──────
                    //
                    // The three entries that are *about the database as a
                    // whole*, together and behind their own separator, rather
                    // than Export filed with the read entries and Import with
                    // the writing ones. Import and Export are one round trip and
                    // read as a pair; Create is the third thing you come to a
                    // database node to do.
                    //
                    // **Import leads, and the order is not alphabetical.** It is
                    // the entry that changes the database, so it takes the slot
                    // furthest from the pointer's resting place after a
                    // right-click — the same reasoning that keeps Drop last in
                    // every other menu here.
                    entries.push(MenuEntry::Separator);
                    {
                        let iui = import_ui.clone();
                        let db = menu.name.clone();
                        // Dimmed on a read-only connection, like the `Create ▸`
                        // two rows below. The run is refused either way
                        // (`sql::script_verdict` blocks before the file is
                        // opened), but without this the refusal arrives after a
                        // modal, a file dialog and an 8 MB probe — an answer the
                        // menu could have given for free.
                        entries.push(
                            MenuEntry::action(tr!("tree-import"), move || {
                                let ctx = crate::table_designer::edit_ctx(iui.conn);
                                crate::script_view::open_script(
                                    iui.script,
                                    iui.dump,
                                    ctx.conn_id,
                                    db.clone(),
                                    None,
                                    ctx.dialect,
                                );
                            })
                            .disabled(conn_read_only(&connections, active_conn)),
                        );
                    }
                    entries.push(export_submenu(&dump_ctx, &menu.name, None, None));
                    // The engine's own backup beside Export, and its restore:
                    // in the terminal, through the engine's tools (`core::launch`).
                    // A backup is a file on this machine, so a read-only
                    // connection may take one, as it may export — except
                    // where the server writes it (`launch::backup_writes_server`,
                    // SQL Server's `BACKUP DATABASE`), and there it is dimmed; a
                    // restore writes the whole database, so it is dimmed too.
                    {
                        let backup = backup_db.clone();
                        let db = menu.name.clone();
                        let writes = schemaic_core::launch::backup_writes_server(
                            crate::table_designer::edit_ctx(import_ui.conn).dialect,
                        );
                        entries.push(
                            MenuEntry::action(tr!("tree-back-up"), move || (backup)(db.clone()))
                                .disabled(writes && conn_read_only(&connections, active_conn)),
                        );
                    }
                    if schemaic_core::launch::restore_offered(
                        crate::table_designer::edit_ctx(import_ui.conn).dialect,
                    ) {
                        let restore = restore_db.clone();
                        let db = menu.name.clone();
                        entries.push(
                            MenuEntry::action(tr!("tree-restore-from-file"), move || {
                                (restore)(db.clone())
                            })
                            .disabled(conn_read_only(&connections, active_conn)),
                        );
                    }
                    // On PostgreSQL a database node stands for its `public`
                    // namespace, on SQL Server for `dbo` (other namespaces get
                    // their own node), so a new
                    // table lands where the tree says it will.
                    {
                        let ns = crate::table_designer::default_schema(import_ui.conn);
                        entries.extend(create_submenu(
                            import_ui.conn,
                            import_ui.schema,
                            import_ui.ddl,
                            &import_ui.schema_actions,
                            &menu.name,
                            ns.as_deref(),
                            conn_read_only(&connections, active_conn),
                        ));
                    }
                    // **Last, like every other Drop** — the row a right-click
                    // must not land the cursor on. This is the largest one in
                    // the app: everything the other five can drop, at once.
                    //
                    // Absent rather than dimmed where the engine has no such
                    // statement (SQLite, where a database is a file), the same
                    // call the Create entries above make.
                    if schemaic_core::ddl::supports_database_editing(
                        crate::table_designer::edit_ctx(import_ui.conn).dialect,
                    ) {
                        let ui = import_ui.clone();
                        let db = menu.name.clone();
                        entries.push(
                            MenuEntry::action_colored(tr!("tree-drop"), theme::error, move || {
                                // **Straight to the preview.** A confirm asked
                                // first with the change's own risk sentence, and
                                // the preview then said it again over Apply —
                                // the same question twice. The preview's warning
                                // is that sentence (`Change::risks`), naming the
                                // database and everything in it.
                                let ctx = crate::table_designer::edit_ctx(ui.conn);
                                let on = drop_database_target(&ctx, &db);
                                crate::ddl_preview::preview_container(
                                    ui.ddl,
                                    on,
                                    &db,
                                    schemaic_core::ddl::Change::DropDatabase { name: db.clone() },
                                );
                            })
                            .disabled(conn_read_only(&connections, active_conn)),
                        );
                    }
                }
                // One of PostgreSQL's standalone objects. Deliberately the same
                // shape as the table menu — copy, DDL, refresh, then the writing
                // group — so a type isn't a second-class node with its own idiom.
                CtxKind::Object {
                    database,
                    item,
                    ddl,
                } => {
                    let kind = item.kind();
                    // `database.schema.name`, the shape the table entry uses and
                    // for the same reason. `menu.name` is the *display* name,
                    // whose job is to drop `public` — so for the common case it
                    // was byte-identical to "Name" above and resolved through
                    // whatever `search_path` happened to be.
                    let qualified = format!(
                        "{database}.{}",
                        schemaic_core::schema::display_name(item.schema(), item.name())
                    );
                    entries.push(MenuEntry::action(
                        tr!("tree-copy-name"),
                        copy(item.name().to_string()),
                    ));
                    entries.push(MenuEntry::action(
                        tr!("tree-copy-qualified-name"),
                        copy(qualified),
                    ));
                    // What calls a routine — views, other routines, triggers
                    // and table expressions (`core::used_by`).
                    if let Some(r) = item.routine() {
                        let used_by = import_ui.overlay.used_by;
                        let target = crate::UsedByTarget {
                            database: database.clone(),
                            schema: r.schema.clone(),
                            name: r.name.clone(),
                            column: None,
                            routine: true,
                        };
                        entries.push(MenuEntry::action(tr!("tree-used-by"), move || {
                            used_by.set(Some(target.clone()))
                        }));
                    }
                    {
                        let oq = open_query.clone();
                        let db = database.clone();
                        entries.push(MenuEntry::action(tr!("tree-generate-ddl"), move || {
                            let _ = floem::Clipboard::set_contents(ddl.clone());
                            (oq)(ddl.clone(), Some(db.clone()));
                        }));
                    }
                    {
                        let rf = refresh_db.clone();
                        let db = database.clone();
                        entries.push(MenuEntry::action(tr!("tree-refresh"), move || {
                            (rf)(db.clone())
                        }));
                    }
                    entries.push(MenuEntry::Separator);
                    // Absent, not dimmed, for an extension: it has no form,
                    // which no state of the connection changes — the row's
                    // write is its Drop.
                    if item.extension().is_none() {
                        let ui = import_ui.clone();
                        let (db, obj) = (database.clone(), item.clone());
                        let read_only = conn_read_only(&connections, active_conn);
                        let editable = crate::object_editor::is_editable_object(&obj);
                        // Named, not a bare "Edit": one tree holds types, domains,
                        // sequences, synonyms and more, and the menu is the only thing that says
                        // which of them the row under the cursor is.
                        entries.push(
                            MenuEntry::action(
                                tr!("tree-edit-kind", kind = crate::i18n::object_kind(kind)),
                                move || {
                                    crate::object_editor::open_for_object(
                                        ui.conn,
                                        ui.schema,
                                        ui.ddl,
                                        &ui.schema_actions,
                                        &db,
                                        &obj,
                                    );
                                },
                            )
                            .disabled(read_only || !editable),
                        );
                    }
                    if object_drop_offered(
                        &item,
                        crate::table_designer::edit_ctx(import_ui.conn).dialect,
                    ) {
                        let ui = import_ui.clone();
                        let (db, obj) = (database.clone(), item.clone());
                        let label = menu.name.clone();
                        let read_only = conn_read_only(&connections, active_conn);
                        // An identity column's counter is part of the column:
                        // PostgreSQL refuses `DROP SEQUENCE` on one and says to
                        // drop the column instead. Offering it would be an entry
                        // that can only ever fail.
                        let internal = obj.is_internal();
                        entries.push(
                            MenuEntry::action_colored(tr!("tree-drop"), theme::error, move || {
                                // Straight to the preview, which names the drop
                                // and its statement; a plain "Drop x? This can't
                                // be undone." asked first made it ask twice.
                                let ctx = crate::table_designer::edit_ctx(ui.conn);
                                // The routine, the event or the plain object —
                                // whichever the row holds, and the same set the
                                // gate above asked about (`ddl::drop_item`).
                                let cs = schemaic_core::ddl::drop_item(&obj, ctx.dialect);
                                crate::ddl_preview::open_preview(
                                    ui.ddl,
                                    crate::ddl_preview::preview_of(
                                        ctx.conn_id,
                                        &db,
                                        label.clone(),
                                        &cs,
                                        ctx.read_only,
                                    ),
                                );
                            })
                            .disabled(read_only || internal),
                        );
                    }
                }
                CtxKind::Schema { database, ddl } => {
                    entries.push(MenuEntry::action(
                        tr!("tree-copy-name"),
                        copy(menu.name.clone()),
                    ));
                    // The whole namespace as one CREATE script — the schema-level
                    // analog of a table's "Generate DDL" (same clipboard + new-tab
                    // behaviour). Empty for a namespace with no tables, in which
                    // case there's nothing to offer.
                    if !ddl.is_empty() {
                        let oq = open_query.clone();
                        let db = database.clone();
                        entries.push(MenuEntry::action(tr!("tree-generate-ddl"), move || {
                            let _ = floem::Clipboard::set_contents(ddl.clone());
                            (oq)(ddl.clone(), Some(db.clone()));
                        }));
                    }
                    // A namespace is introspected as part of its database, so
                    // refreshing targets the database.
                    let rf = refresh_db.clone();
                    let refresh_database = database.clone();
                    entries.push(MenuEntry::action(tr!("tree-refresh"), move || {
                        (rf)(refresh_database.clone())
                    }));
                    // ── Import, Export, Create ────────────────────────────────
                    //
                    // The database node's group, repeated here so a namespace is
                    // not a second-class node with its own idiom. This was also
                    // the one menu where `Create` sat between two read entries
                    // with no boundary at all.
                    entries.push(MenuEntry::Separator);
                    // The namespace is carried for the modal's **title only**: a
                    // script's statements name their own objects, so this cannot
                    // promise to confine the run to `sales` the way the Export
                    // below it confines the file.
                    {
                        let iui = import_ui.clone();
                        let db = database.clone();
                        let ns = menu.name.clone();
                        // Dimmed on a read-only connection, as on the database
                        // node above and for the same reason.
                        entries.push(
                            MenuEntry::action(tr!("tree-import"), move || {
                                let ctx = crate::table_designer::edit_ctx(iui.conn);
                                crate::script_view::open_script(
                                    iui.script,
                                    iui.dump,
                                    ctx.conn_id,
                                    db.clone(),
                                    Some(ns.clone()),
                                    ctx.dialect,
                                );
                            })
                            .disabled(conn_read_only(&connections, active_conn)),
                        );
                    }
                    // This one *is* confined: the picker is filtered to the
                    // namespace, so a `sales` export carries no `public` table.
                    entries.push(export_submenu(&dump_ctx, &database, Some(&menu.name), None));
                    entries.extend(create_submenu(
                        import_ui.conn,
                        import_ui.schema,
                        import_ui.ddl,
                        &import_ui.schema_actions,
                        &database,
                        Some(&menu.name),
                        conn_read_only(&connections, active_conn),
                    ));
                    // Last, like every other Drop. Unlike the database node's,
                    // this one cannot silently destroy: Schemaic never sends
                    // `CASCADE`, so a namespace that still holds anything is
                    // refused by the server — which is what the preview's risk
                    // sentence says. Straight to the preview, as the database's
                    // Drop is, rather than asking first and then again.
                    if schemaic_core::ddl::supports_namespace_editing(
                        crate::table_designer::edit_ctx(import_ui.conn).dialect,
                    ) {
                        let ui = import_ui.clone();
                        let (db, ns) = (database.clone(), menu.name.clone());
                        entries.push(
                            MenuEntry::action_colored(tr!("tree-drop"), theme::error, move || {
                                let ctx = crate::table_designer::edit_ctx(ui.conn);
                                let on = crate::ddl_preview::PlanTarget {
                                    conn_id: ctx.conn_id,
                                    // A namespace is dropped **in** its database.
                                    database: db.clone(),
                                    dialect: ctx.dialect,
                                    read_only: ctx.read_only,
                                };
                                crate::ddl_preview::preview_container(
                                    ui.ddl,
                                    on,
                                    &ns,
                                    schemaic_core::ddl::Change::DropSchema { name: ns.clone() },
                                );
                            })
                            .disabled(conn_read_only(&connections, active_conn)),
                        );
                    }
                }
                // A `Types`/`Domains`/`Sequences` folder. The menu is about the
                // set, not the row: a folder has no name worth copying and
                // nothing to open, so it carries the read group's script and
                // refresh, then the one thing you actually come here for —
                // making another of what it holds.
                CtxKind::ObjectGroup {
                    database,
                    schema,
                    kind,
                    ddl,
                } => {
                    if !ddl.is_empty() {
                        let oq = open_query.clone();
                        let db = database.clone();
                        entries.push(MenuEntry::action(tr!("tree-generate-ddl"), move || {
                            let _ = floem::Clipboard::set_contents(ddl.clone());
                            (oq)(ddl.clone(), Some(db.clone()));
                        }));
                    }
                    {
                        let rf = refresh_db.clone();
                        let db = database.clone();
                        entries.push(MenuEntry::action(tr!("tree-refresh"), move || {
                            (rf)(db.clone())
                        }));
                    }
                    // Absent where the engine has no form for the kind — SQL
                    // Server's Sequences folder would otherwise open
                    // PostgreSQL's sequence form, whose plan it refuses.
                    let creates = schemaic_core::ddl::supports_object_creation(
                        crate::table_designer::edit_ctx(import_ui.conn).dialect,
                        kind,
                    );
                    if creates {
                        entries.push(MenuEntry::Separator);
                    }
                    if creates {
                        let ui = import_ui.clone();
                        let (db, ns) = (database.clone(), schema.clone());
                        // Flat and kind-named, not a `Create` submenu: the folder
                        // has already said which kind, so a submenu would open
                        // onto one live entry and two that belong to the folders
                        // either side of it. Same lower-case spelling as the
                        // object row's "Edit type".
                        entries.push(
                            MenuEntry::action(
                                tr!("tree-create-kind", kind = crate::i18n::object_kind(kind)),
                                move || {
                                    crate::object_editor::open_for_new(
                                        ui.conn,
                                        ui.schema,
                                        ui.ddl,
                                        &ui.schema_actions,
                                        &db,
                                        ns.as_deref(),
                                        kind,
                                    );
                                },
                            )
                            .disabled(conn_read_only(&connections, active_conn)),
                        );
                    }
                    // The Extensions folder's Create is the picker, not the
                    // object editor (which has no extension form, so
                    // `creates` is false for it) — the same entry the
                    // database node's Create submenu carries.
                    if kind == schemaic_core::ddl::ObjectKind::Extension
                        && schemaic_core::ddl::supports_extensions(
                            crate::table_designer::edit_ctx(import_ui.conn).dialect,
                        )
                    {
                        let ui = import_ui.clone();
                        let db = database.clone();
                        entries.push(MenuEntry::Separator);
                        entries.push(
                            MenuEntry::action(tr!("tree-folder-create-extension"), move || {
                                crate::database_editor::open_for_extension(
                                    ui.conn,
                                    ui.schema,
                                    ui.ddl,
                                    &ui.schema_actions.extensions,
                                    &db,
                                );
                            })
                            .disabled(conn_read_only(&connections, active_conn)),
                        );
                    }
                }
                CtxKind::Table {
                    database,
                    schema,
                    table,
                    ddl,
                } => {
                    let source = TableSource::new(database.clone(), schema.clone(), table.clone());
                    // `database.schema.table` on PostgreSQL outside `public`, so
                    // "Copy qualified name" names something that actually resolves.
                    let qualified = format!("{database}.{}", source.display());
                    let refresh_database = database.clone();
                    // "Open": focus the tab already showing this table, else open one.
                    {
                        let ot = open_table.clone();
                        let src = source.clone();
                        entries.push(MenuEntry::action(tr!("tree-open"), move || {
                            (ot)(src.clone())
                        }));
                    }
                    // "Open in new tab" is only useful (and only shown) when a tab
                    // for this table is already open — otherwise it does exactly
                    // what "Open" does. Match connection too (H13): a same-named
                    // table under another connection isn't "this table".
                    let already_open = tabs.with_untracked(|v| {
                        v.iter().any(|t| {
                            t.source.get_untracked().as_ref() == Some(&source)
                                && t.conn_id.get_untracked() == active_conn.get_untracked()
                        })
                    });
                    if already_open {
                        let otn = open_table_new.clone();
                        let src = source.clone();
                        entries.push(MenuEntry::action(tr!("tree-open-in-new-tab"), move || {
                            (otn)(src.clone())
                        }));
                    }
                    // The read group opens here, and its first two entries are
                    // the same two every menu in this tree opens with. Flat, not
                    // a "Copy" submenu: two children behind a hover is a hover
                    // spent on the most-used entry in the menu.
                    entries.push(MenuEntry::Separator);
                    entries.push(MenuEntry::action(
                        tr!("tree-copy-name"),
                        copy(menu.name.clone()),
                    ));
                    entries.push(MenuEntry::action(
                        tr!("tree-copy-qualified-name"),
                        copy(qualified),
                    ));
                    // The full `TableInfo` (columns, nullability) that the
                    // schema-editing entries below map onto, and which only
                    // exists once the schema has loaded. Read here rather than
                    // there because Properties — the first entry to want it —
                    // sits above them.
                    let info = db_nodes.with_untracked(|nodes| {
                        nodes
                            .iter()
                            .find(|n| n.database == *database)
                            .and_then(|n| match n.schema.get_untracked() {
                                schemaic_core::schema::SchemaState::Loaded(db) => db
                                    .tables
                                    .iter()
                                    .find(|t| {
                                        t.name == *table && t.schema.as_deref() == schema.as_deref()
                                    })
                                    .cloned(),
                                _ => None,
                            })
                    });
                    let is_view = info.as_ref().is_some_and(|i| i.is_view);
                    // The three-answer question the entry helpers ask; a
                    // MariaDB sequence is neither of the two above.
                    let shape = info.as_ref().map(|i| i.shape()).unwrap_or_default();
                    // Sizes, row estimate and index usage — the one surface that
                    // reports them. Offered for a view too: it has no storage of
                    // its own, and the panel says so rather than the menu hiding
                    // the question.
                    {
                        let ui = import_ui.clone();
                        let (db, ns, tbl) = (database.clone(), schema.clone(), table.clone());
                        entries.push(MenuEntry::action(tr!("tree-properties"), move || {
                            crate::properties::open_for_table(
                                ui.overlay,
                                active_conn.get_untracked(),
                                &db,
                                ns.as_deref(),
                                &tbl,
                                is_view,
                            );
                        }));
                    }
                    // What depends on it — before a drop, a rename or a column
                    // change, the question worth asking (`core::used_by`).
                    {
                        let used_by = import_ui.overlay.used_by;
                        let (db, ns, tbl) = (database.clone(), schema.clone(), table.clone());
                        entries.push(MenuEntry::action(tr!("tree-used-by"), move || {
                            used_by.set(Some(crate::UsedByTarget {
                                database: db.clone(),
                                schema: ns.clone(),
                                name: tbl.clone(),
                                column: None,
                                routine: false,
                            }));
                        }));
                    }
                    // Watch this table for row changes — the same action the
                    // results toolbar offers, next to Properties there and here
                    // for the same reason: both report on the table as it is,
                    // rather than on its structure. Offered for a view too; the
                    // monitor says "No row key for this table" when it can't
                    // diff one, which is a better answer than a missing entry
                    // (see [`crate::grid::GridCtx::open_monitor`]).
                    {
                        let om = open_monitor.clone();
                        let src = source.clone();
                        entries.push(MenuEntry::action(tr!("tree-live-monitor"), move || {
                            (om)(active_conn.get_untracked(), src.clone());
                        }));
                    }
                    // ER diagram seeded on this table's FK neighbourhood.
                    {
                        let db = database.clone();
                        // The seed is a diagram *node id*, which is the display
                        // name — so a table outside `public` seeds `sales.orders`
                        // and can't be confused with a same-named one elsewhere.
                        let seed_id = source.display();
                        entries.push(MenuEntry::action(tr!("tree-er-diagram"), move || {
                            erd.set(Some(crate::ErdTarget {
                                conn_id: active_conn.get_untracked(),
                                database: db.clone(),
                                seed: schemaic_core::erd::DiagramSeed::Table(seed_id.clone()),
                            }));
                        }));
                    }
                    // The database's comparison, narrowed to this object: beside
                    // the ER diagram for the database menu's reason — a reading
                    // that writes nothing itself.
                    {
                        let ui = import_ui.clone();
                        let (db, ns, tbl) = (database.clone(), schema.clone(), table.clone());
                        entries.push(MenuEntry::action(tr!("tree-compare-with"), move || {
                            crate::compare_view::open_compare(
                                ui.overlay,
                                active_conn.get_untracked(),
                                &db,
                                Some((ns.clone(), tbl.clone())),
                            );
                        }));
                    }
                    // ── Generate ─────────────────────────────────────────────
                    // Each entry copies its statement *and* opens it in a query
                    // tab, which is what this entry has always done.
                    //
                    // A **submenu only where there is more than one thing to
                    // generate**: a table has four, and four more flat entries in
                    // a menu this long is worse than one hover. A view has one —
                    // its `CREATE` — and a lone child behind a hover is a hover
                    // spent on nothing, the same rule that keeps the two Copy
                    // entries flat above.
                    //
                    // The DML three are **drafts, not statements**:
                    // `core::skeleton` writes named placeholders, so one run by
                    // reflex fails to parse instead of writing empty rows — and
                    // its `WHERE` is `browse_key_columns`, the key the grid's
                    // write-back addresses a row with, rather than a second
                    // opinion about what identifies a row.
                    let generate = {
                        let oq = open_query.clone();
                        let db = database.clone();
                        move |sql: String| {
                            let oq = oq.clone();
                            let db = db.clone();
                            move || {
                                let _ = floem::Clipboard::set_contents(sql.clone());
                                // The tab is bound to *this* table's database,
                                // not to wherever a new tab would have started.
                                (oq)(sql.clone(), Some(db.clone()));
                            }
                        }
                    };
                    match info.as_ref().filter(|_| !is_view) {
                        Some(t) => {
                            // Built into a binding first, like the Colour swatches
                            // — a child constructor within three lines of the
                            // `entries.push(` reads as a top-level entry to
                            // `menu_order_gate`, which would then demand a place
                            // in the skeleton for a label that isn't in the menu.
                            let dialect = crate::table_designer::edit_ctx(import_ui.conn).dialect;
                            let db = database.as_str();
                            let items = vec![
                                MenuEntry::action(
                                    tr!("tree-generate-create"),
                                    generate(ddl.clone()),
                                ),
                                MenuEntry::action(
                                    tr!("tree-generate-insert"),
                                    generate(insert_skeleton(dialect, db, t)),
                                ),
                                MenuEntry::action(
                                    tr!("tree-generate-update"),
                                    generate(update_skeleton(dialect, db, t)),
                                ),
                                MenuEntry::action(
                                    tr!("tree-generate-delete"),
                                    generate(delete_skeleton(dialect, db, t)),
                                ),
                            ];
                            entries.push(MenuEntry::sub(tr!("tree-generate"), items));
                        }
                        // A view, or a table whose schema hasn't loaded — the
                        // DDL is in hand either way, and nothing else is.
                        None => {
                            entries.push(MenuEntry::action(tr!("tree-generate-ddl"), generate(ddl)))
                        }
                    }
                    // Refresh closes the read group in every menu in this tree.
                    // It used to sit between Copy and Properties, splitting the
                    // three entries that show you something — and it doesn't act
                    // on the table at all: a table is introspected as part of
                    // its database, so this targets the database.
                    let rf = refresh_db.clone();
                    entries.push(MenuEntry::action(tr!("tree-refresh"), move || {
                        (rf)(refresh_database.clone())
                    }));
                    // ── How this table *looks* in the tree ────────────────────
                    // The database menu's colour group, one level down: preset
                    // swatches + None, stored per (connection, database, display
                    // name) and shown as a dot on this row — and, because the ER
                    // diagram is the one surface with room for a fill, as a tint on
                    // this table's card header there.
                    entries.push(MenuEntry::Separator);
                    {
                        // The *display* name, matching what `TableColorRule` keys
                        // on and what an ERD node id is: `sales.orders` outside
                        // `public`, so two namespaces' `orders` colour separately.
                        let key = source.display();
                        let mut swatches: Vec<MenuEntry> = crate::CONN_COLOR_PRESETS
                            .iter()
                            .map(|(name, hex, cfn)| {
                                let tc = table_colors;
                                let db = database.clone();
                                let tbl = key.clone();
                                let hex = hex.to_string();
                                MenuEntry::action_icon(name(), (icons::DOT, *cfn), move || {
                                    let cid = active_conn.get_untracked();
                                    tc.update(|r| {
                                        schemaic_core::db_color::table_upsert(
                                            r,
                                            cid,
                                            &db,
                                            &tbl,
                                            Some(hex.clone()),
                                        )
                                    });
                                })
                            })
                            .collect();
                        swatches.push(MenuEntry::Separator);
                        {
                            let tc = table_colors;
                            let db = database.clone();
                            let tbl = key.clone();
                            swatches.push(MenuEntry::action(tr!("tree-colour-none"), move || {
                                let cid = active_conn.get_untracked();
                                tc.update(|r| {
                                    schemaic_core::db_color::table_upsert(r, cid, &db, &tbl, None)
                                });
                            }));
                        }
                        entries.push(MenuEntry::sub(tr!("tree-colour"), swatches));
                    }
                    // Its own group, just above AI explain: everything that
                    // *writes* — import and schema editing — reads as one set
                    // rather than trailing off the end of the read-only ones,
                    // with the two that can't be taken back last inside it.
                    entries.push(MenuEntry::Separator);
                    {
                        let read_only = conn_read_only(&connections, active_conn);
                        let ui = import_ui.clone();
                        let db = database.clone();
                        let ns = schema.clone();
                        let has_columns = info.as_ref().is_some_and(|i| !i.columns.is_empty());
                        let dialect = crate::table_designer::edit_ctx(ui.conn).dialect;
                        // A view Schemaic can edit — read before `info` is moved
                        // into the Import entry below.
                        let editable_view = crate::view_editor::is_editable_view(info.as_ref());
                        // An Open data file view reading a CSV whose options
                        // the dialog can rewrite whole (`data_file::csv_view_of`)
                        // — only in a data session, which is DuckDB's alone.
                        let data_session = connections.with_untracked(|cs| {
                            let id = active_conn.get_untracked();
                            cs.iter().any(|c| c.id == id && c.is_data_session())
                        });
                        let csv_view = info
                            .as_ref()
                            .filter(|_| is_view && data_session && editable_view)
                            .and_then(|i| i.view_definition.as_deref())
                            .and_then(schemaic_core::data_file::csv_view_of);
                        // **Read, not inferred.** This was `is_view &&
                        // !editable_view`, which is true today only because a
                        // materialized view is the one thing `is_editable_view`
                        // refuses — give it a second reason to refuse and every
                        // entry gated on this (Triggers, and now Refresh view,
                        // which sends a statement a plain view answers with an
                        // error) starts believing an ordinary view is one.
                        let materialized = info
                            .as_ref()
                            .is_some_and(schemaic_core::ddl::is_materialized_view);
                        // Read here for the same reason `editable_view` is: the
                        // Import entry below moves `info` into its closure.
                        let triggers = info
                            .as_ref()
                            .map(|i| i.triggers.clone())
                            .unwrap_or_default();
                        // The whole refresh decision, made in `core` over this
                        // view's own indexes rather than assembled here — see
                        // `ddl::refresh_view_change`, which exists so the
                        // composition is testable at all. `None` for anything
                        // that is not a materialized view.
                        let refresh_change = info
                            .as_ref()
                            .and_then(schemaic_core::ddl::refresh_view_change);
                        // What a view cannot have at all is **absent**, not
                        // dimmed — see `object_entries`, which owns that split
                        // and is where the PostgreSQL-view-has-triggers case is
                        // stated.
                        let offers = object_entries(shape, dialect, materialized);
                        if offers.import {
                            entries.push(
                                MenuEntry::action(tr!("tree-import"), move || {
                                    if let Some(info) = info.clone() {
                                        crate::import_view::open_import(
                                            ui.import,
                                            crate::ImportTargetInfo {
                                                conn_id: active_conn.get_untracked(),
                                                database: db.clone(),
                                                schema: ns.clone(),
                                                table: info,
                                            },
                                        );
                                    }
                                })
                                // A table whose schema hasn't loaded has no
                                // columns to map onto.
                                .disabled(read_only || !has_columns),
                            );
                        }
                        // **Directly below Import**, because here the two are the
                        // file pair — the same modal a database node opens, with
                        // this table the only one ticked and the rest of the
                        // database one click away. Offered on a read-only
                        // connection, unlike Import: this reads the server and
                        // writes a local file.
                        entries.push(export_submenu(
                            &dump_ctx,
                            &database,
                            // The picker still offers the whole database: the
                            // namespace here is the *table's*, and narrowing to
                            // it would hide the neighbours this table's foreign
                            // keys point at.
                            None,
                            Some(&schemaic_core::schema::display_name(
                                schema.as_deref(),
                                &table,
                            )),
                        ));
                        // **Beside the export**, the other way a table leaves
                        // here — into a database rather than a file. Offered on
                        // a read-only connection too: it only reads this one,
                        // and the target's flag is asked at the preview's Apply.
                        // A table only, and only where the engine can write one
                        // (`offers.edit`), since the copy is a `CREATE TABLE`.
                        if offers.edit && !is_view {
                            let copy_open = import_ui.overlay.copy_table;
                            let (db, ns, tbl) = (database.clone(), schema.clone(), table.clone());
                            entries.push(MenuEntry::action(tr!("tree-copy-to"), move || {
                                copy_open.set(Some(crate::CopySource {
                                    conn_id: active_conn.get_untracked(),
                                    database: db.clone(),
                                    schema: ns.clone(),
                                    table: tbl.clone(),
                                }));
                            }));
                        }

                        // ── Schema editing ────────────────────────────────────
                        // Everything here ends at the DDL preview; nothing runs
                        // a statement from the menu. Absent entirely where the
                        // engine can't express the edit (`object_entries`, which
                        // asks `ddl::supports_table_design` and its siblings)
                        // rather than dimmed: "not supported" and "not here" are
                        // different answers, and dimming gives the second one.
                        // Every engine can, SQLite, SQL Server and DuckDB by
                        // rebuilding the table where `ALTER` cannot.
                        if offers.edit {
                            let ui = import_ui.clone();
                            let (db, ns, tbl) = (database.clone(), schema.clone(), table.clone());
                            // Same entry, two editors: a view is a name and a
                            // SELECT, so it gets its own modal rather than the
                            // designer's list-plus-form. The label says which,
                            // since the two rows look alike in the tree.
                            entries.push(
                                MenuEntry::action(
                                    if is_view {
                                        tr!("tree-edit-view")
                                    } else {
                                        tr!("tree-edit-table")
                                    },
                                    move || {
                                        if is_view {
                                            crate::view_editor::open_for_view(
                                                ui.conn,
                                                ui.schema,
                                                ui.ddl,
                                                &ui.schema_actions.view_algorithm,
                                                &db,
                                                ns.as_deref(),
                                                &tbl,
                                            );
                                        } else {
                                            crate::table_designer::open_for_table(
                                                ui.conn,
                                                ui.schema,
                                                ui.ddl,
                                                &db,
                                                ns.as_deref(),
                                                &tbl,
                                                crate::table_designer::DesignerFocus::Table,
                                            );
                                        }
                                    },
                                )
                                // A read-only connection may not, an unloaded
                                // schema has nothing to edit from, and a
                                // materialized view has no `CREATE OR REPLACE`
                                // to edit it with.
                                //
                                // **`read_only` was the term this entry and
                                // Triggers below were the only two in the block
                                // to omit** — bound at the top of it and used by
                                // eight siblings, including every Drop. So the
                                // menu offered a live Edit table beside a dimmed
                                // Truncate on the same connection, and
                                // `properties.rs`' handoff cited this entry as
                                // its reference for a term it did not have.
                                .disabled(
                                    read_only
                                        || if is_view {
                                            !editable_view
                                        } else {
                                            !has_columns
                                        },
                                ),
                            );
                        }
                        // *CSV read options*, under Edit view: the same editor,
                        // opened on the view with its `read_csv` call rewritten
                        // for the delimiter and header the dialog is told.
                        if offers.edit
                            && let Some(csv) = csv_view
                        {
                            let ui = import_ui.clone();
                            let open = import_ui.overlay.csv_options;
                            let (db, ns, tbl) = (database.clone(), schema.clone(), table.clone());
                            entries.push(
                                MenuEntry::action(tr!("tree-csv-read-options"), move || {
                                    let ui = ui.clone();
                                    let (db, ns, tbl) = (db.clone(), ns.clone(), tbl.clone());
                                    let path = csv.path.clone();
                                    open.set(Some(crate::CsvOptionsRequest {
                                        view: tbl.clone(),
                                        options: csv.options,
                                        apply: std::rc::Rc::new(move |options| {
                                            crate::view_editor::open_for_view_with_body(
                                                ui.conn,
                                                ui.schema,
                                                ui.ddl,
                                                &ui.schema_actions.view_algorithm,
                                                &db,
                                                ns.as_deref(),
                                                &tbl,
                                                Some(schemaic_core::data_file::csv_view_body(
                                                    &path, options,
                                                )),
                                            );
                                        }),
                                    }));
                                })
                                .disabled(read_only),
                            );
                        }
                        // Triggers: one entry opening a modal over the table's
                        // whole set — list on the left, the selected trigger's
                        // form on the right. Its own plan rather than a designer
                        // tab, because a trigger needs its own statement and
                        // can't join the table's coalesced `ALTER TABLE`.
                        if offers.triggers {
                            let ui = import_ui.clone();
                            let (db, ns, tbl) = (database.clone(), schema.clone(), table.clone());
                            let n = triggers.len();
                            entries.push(
                                MenuEntry::action(
                                    // No ellipsis: every entry in this menu opens
                                    // something, so it says nothing, and the count
                                    // is the useful half. Bare when there are none
                                    // — "(0)" reads as a broken count.
                                    if n == 0 {
                                        tr!("tree-triggers")
                                    } else {
                                        tr!("tree-triggers-count", n = n)
                                    },
                                    move || {
                                        crate::trigger_editor::open_for_table(
                                            ui.conn,
                                            ui.schema,
                                            ui.ddl,
                                            &ui.schema_actions,
                                            &db,
                                            ns.as_deref(),
                                            &tbl,
                                        )
                                    },
                                )
                                // A read-only connection may not edit them, and
                                // an unloaded schema has no trigger list to
                                // show. Which *objects* can have triggers at
                                // all is `view_has_no_triggers` above, and
                                // decides whether this entry exists rather than
                                // dimming it.
                                .disabled(read_only || !has_columns),
                            );
                        }
                        // **Not the `Refresh` above.** That one re-reads the
                        // database's schema into the tree and is in the read
                        // group; this re-runs the view's query on the server and
                        // replaces every row it stores, so it belongs here with
                        // the entries that write. The label says which — and it
                        // is only ever in the menu for a materialized view, the
                        // only object that has stored rows to rebuild.
                        //
                        // No confirmation: it destroys nothing (`Change::risks`
                        // is empty, so the preview's Apply stays `Primary`), and
                        // the consequence that *is* worth knowing — a plain
                        // refresh locks readers out for the duration — is the
                        // change summary the preview opens on.
                        //
                        // Both halves have to say yes, and they answer different
                        // questions: `offers.refresh_view` is the **engine's** —
                        // can this dialect emit the statement — and
                        // `refresh_change` is the **view's**, carrying which of
                        // the two forms this one takes. Matched as a pair so
                        // neither can be taken for the other.
                        if let (true, Some(change)) = (offers.refresh_view, refresh_change) {
                            let ui = import_ui.clone();
                            let (db, ns, tbl) = (database.clone(), schema.clone(), table.clone());
                            entries.push(
                                MenuEntry::action(tr!("tree-refresh-view"), move || {
                                    crate::ddl_preview::preview_change(
                                        ui.conn,
                                        ui.ddl,
                                        &db,
                                        &tbl,
                                        ns.as_deref(),
                                        change.clone(),
                                    );
                                })
                                .disabled(read_only),
                            );
                        }
                        // Truncate can't be taken back and sits next to harmless
                        // entries, so it asks first and *then* shows the plan.
                        // Drop used to as well, and asked twice for it; it now
                        // relies on the preview alone, as everything else does,
                        // whose warning names the consequence.
                        //
                        // Drop applies to a view; Truncate does not — a view owns
                        // no rows to delete — so only the second is conditional.
                        //
                        // Both name the *scale* of what goes when a row figure is
                        // already in hand: "Delete all ~4.2m rows in orders?" is
                        // a different question from "delete every row", and the
                        // difference is the one the user wants before clicking.
                        // Read from the tree's statistics cache and never
                        // fetched — this menu is built on the right-click, so a
                        // round trip here would either block it or land after the
                        // modal is already up. Whether a figure in hand is worth
                        // naming at all is `stats::truncate_prompt`'s decision.
                        let rows = crate::db_stats_slot(db_nodes, &database).and_then(|slot| {
                            slot.with_untracked(|st| match st {
                                crate::DbStatsState::Loaded(set) => set
                                    .get(schema.as_deref(), &table)
                                    .and_then(schemaic_core::stats::TableStats::row_count),
                                _ => None,
                            })
                        });
                        if offers.truncate {
                            let ui = import_ui.clone();
                            let confirm = ui.overlay.confirm;
                            let (db, ns, tbl) = (database.clone(), schema.clone(), table.clone());
                            let label = source.display();
                            entries.push(
                                MenuEntry::action_colored(
                                    tr!("tree-truncate"),
                                    theme::error,
                                    move || {
                                        let (ui, db, ns, tbl) =
                                            (ui.clone(), db.clone(), ns.clone(), tbl.clone());
                                        confirm.set(Some(crate::Confirm {
                                            title: tr!("tree-truncate-title"),
                                            message: crate::i18n::truncate_prompt(&label, rows),
                                            resolve: Rc::new(move |yes| {
                                                if yes {
                                                    crate::ddl_preview::preview_change(
                                                        ui.conn,
                                                        ui.ddl,
                                                        &db,
                                                        &tbl,
                                                        ns.as_deref(),
                                                        schemaic_core::ddl::Change::TruncateTable,
                                                    );
                                                }
                                            }),
                                        }));
                                    },
                                )
                                .disabled(read_only),
                            );
                        }
                        if offers.drop {
                            let ui = import_ui.clone();
                            let (db, ns, tbl) = (database.clone(), schema.clone(), table.clone());
                            entries.push(
                                MenuEntry::action_colored(
                                    tr!("tree-drop"),
                                    theme::error,
                                    move || {
                                        let used = crate::used_by_view::dependents_of(
                                            ui.schema,
                                            ui.conn,
                                            &crate::UsedByTarget {
                                                database: db.clone(),
                                                schema: ns.clone(),
                                                name: tbl.clone(),
                                                column: None,
                                                routine: false,
                                            },
                                        );
                                        // **Straight to the preview.** A confirm
                                        // asked first, and then the preview asked
                                        // again with Apply — the same question
                                        // twice. What the confirm said that the
                                        // preview's warning did not — a table's row
                                        // figure, and a sequence named as one
                                        // rather than as the table `DROP TABLE`
                                        // takes it for — `drop_warning` says there.
                                        crate::ddl_preview::preview_change_warning(
                                            ui.conn,
                                            ui.ddl,
                                            &db,
                                            &tbl,
                                            ns.as_deref(),
                                            // `DropTable` for a sequence — see
                                            // `stats::drop_change`, which the gate
                                            // asks about too; its line and its
                                            // warning are worded as a sequence's.
                                            object_drop_change(shape, materialized),
                                            |lines, w| {
                                                let (lines, w) = schemaic_core::stats::drop_preview(
                                                    lines, w, rows, shape,
                                                );
                                                let mut w: Vec<String> = w
                                                    .iter()
                                                    .map(crate::ddl_preview::risk_text)
                                                    .collect();
                                                // What it breaks, named before Apply
                                                // rather than by the next error
                                                // (`core::used_by`).
                                                w.extend(
                                                    used.as_deref()
                                                        .and_then(
                                                            schemaic_core::used_by::drop_listing,
                                                        )
                                                        .map(|l| {
                                                            crate::ddl_preview::used_by_drop_text(
                                                                &l,
                                                            )
                                                        }),
                                                );
                                                (lines, w)
                                            },
                                        );
                                    },
                                )
                                .disabled(read_only),
                            );
                        }
                    }
                }
                CtxKind::Field { source, column } => {
                    entries.push(MenuEntry::action(
                        tr!("tree-copy-name"),
                        copy(menu.name.clone()),
                    ));
                    // `database.schema.table.column` — the one qualification a
                    // column has, and the shape you paste into a query. Built
                    // the way the table entry builds its own.
                    entries.push(MenuEntry::action(
                        tr!("tree-copy-qualified-name"),
                        copy(format!(
                            "{}.{}.{}",
                            source.database,
                            source.display(),
                            column
                        )),
                    ));
                    // What uses this column — the table's views, routines,
                    // triggers and foreign keys that name it (`core::used_by`).
                    {
                        let used_by = import_ui.overlay.used_by;
                        let (src, col) = (source.clone(), column.clone());
                        entries.push(MenuEntry::action(tr!("tree-used-by"), move || {
                            used_by.set(Some(crate::UsedByTarget {
                                database: src.database.clone(),
                                schema: src.schema.clone(),
                                name: src.table.clone(),
                                column: Some(col.clone()),
                                routine: false,
                            }));
                        }));
                    }
                    let read_only = conn_read_only(&connections, active_conn);
                    entries.push(MenuEntry::Separator);
                    let offers = field_entries(
                        crate::table_designer::edit_ctx(import_ui.conn).dialect,
                        source_shape(db_nodes, &source),
                    );
                    if offers.edit {
                        let ui = import_ui.clone();
                        let (src, col) = (source.clone(), column.clone());
                        entries.push(
                            MenuEntry::action(tr!("tree-edit-column"), move || {
                                crate::table_designer::open_for_table(
                                    ui.conn,
                                    ui.schema,
                                    ui.ddl,
                                    &src.database,
                                    src.schema.as_deref(),
                                    &src.table,
                                    crate::table_designer::DesignerFocus::Column(&col),
                                );
                            })
                            // It opens the designer, so it is the same write the
                            // red Drop below it is dimmed for. This entry
                            // carried no `.disabled` at all.
                            .disabled(read_only),
                        );
                    }
                    if offers.drop {
                        let ui = import_ui.clone();
                        let (src, col) = (source.clone(), column.clone());
                        // Through the draft, not as a lone `DropColumn`: the
                        // index over the column and any foreign key standing on
                        // it have to come off first or the server refuses it.
                        //
                        // Red and last, as every other Drop in this tree is —
                        // this one used to be the same colour as Edit column
                        // directly above it.
                        entries.push(
                            MenuEntry::action_colored(tr!("tree-drop"), theme::error, move || {
                                let col = col.clone();
                                crate::table_designer::preview_draft_edit(
                                    ui.conn,
                                    ui.schema,
                                    ui.ddl,
                                    &src.database,
                                    src.schema.as_deref(),
                                    &src.table,
                                    move |d, dialect| {
                                        if let Some(i) =
                                            d.columns.iter().position(|c| c.info.name == col)
                                        {
                                            d.remove_column(i, dialect);
                                        }
                                    },
                                );
                            })
                            .disabled(read_only),
                        );
                    }
                }
                CtxKind::Key {
                    source,
                    index,
                    foreign_key,
                } => {
                    entries.push(MenuEntry::action(
                        tr!("tree-copy-name"),
                        copy(menu.name.clone()),
                    ));
                    let read_only = conn_read_only(&connections, active_conn);
                    entries.push(MenuEntry::Separator);
                    let offers = key_entries(
                        crate::table_designer::edit_ctx(import_ui.conn).dialect,
                        index.constraint.as_deref(),
                        source_shape(db_nodes, &source),
                    );
                    if offers.edit {
                        let ui = import_ui.clone();
                        let src = source.clone();
                        let ix = index.clone();
                        let fk = foreign_key.clone();
                        // Named for what the row *is*, the way the object menu's
                        // "Edit sequence" is — and it lands there: the designer
                        // opens on the Indexes or Foreign keys section with this
                        // entry selected, rather than on the table summary with
                        // the user to find the row again. A PRIMARY row names
                        // the primary key and lands on its first column, which
                        // is where the key is actually edited (the index form's
                        // own hint says so).
                        let label = if fk.is_some() {
                            tr!("tree-edit-foreign-key")
                        } else if ix.is_primary() {
                            tr!("tree-edit-primary-key")
                        } else {
                            tr!("tree-edit-index")
                        };
                        entries.push(
                            MenuEntry::action(label, move || {
                                crate::table_designer::open_for_table(
                                    ui.conn,
                                    ui.schema,
                                    ui.ddl,
                                    &src.database,
                                    src.schema.as_deref(),
                                    &src.table,
                                    crate::table_designer::DesignerFocus::Key {
                                        index: &ix,
                                        foreign_key: fk.as_deref(),
                                    },
                                );
                            })
                            // Same designer as Edit column, and the same write
                            // the two Drops below are dimmed for. This entry
                            // carried no `.disabled` either.
                            .disabled(read_only),
                        );
                    }
                    // A foreign key's backing index can't be dropped while the
                    // constraint stands, so the entry offers the constraint —
                    // which is what the row is really showing.
                    //
                    // Last in the group and red, as every other Drop in this
                    // tree is. This menu used to put it *first* under the
                    // separator with Edit table below it — the one place where
                    // the row your cursor lands on after a right-click was the
                    // irreversible one.
                    match foreign_key {
                        Some(name) if offers.drop_foreign_key => {
                            let ui = import_ui.clone();
                            let src = source.clone();
                            entries.push(
                                MenuEntry::action_colored(
                                    tr!("tree-drop-foreign-key"),
                                    theme::error,
                                    move || {
                                        crate::ddl_preview::preview_change(
                                            ui.conn,
                                            ui.ddl,
                                            &src.database,
                                            &src.table,
                                            src.schema.as_deref(),
                                            schemaic_core::ddl::Change::DropForeignKey {
                                                name: name.clone(),
                                            },
                                        );
                                    },
                                )
                                .disabled(read_only),
                            );
                        }
                        // The primary key isn't dropped on its own — you replace
                        // it, which is a designer edit.
                        None if !index.is_primary() && offers.drop_index => {
                            let ui = import_ui.clone();
                            let src = source.clone();
                            let ix = index.clone();
                            entries.push(
                                MenuEntry::action_colored(
                                    tr!("tree-drop-index"),
                                    theme::error,
                                    move || {
                                        crate::ddl_preview::preview_change(
                                            ui.conn,
                                            ui.ddl,
                                            &src.database,
                                            &src.table,
                                            src.schema.as_deref(),
                                            schemaic_core::ddl::Change::DropIndex {
                                                name: ix.name.clone(),
                                                constraint: ix.constraint.clone(),
                                                // Carried so the preview can say
                                                // duplicates are accepted from now
                                                // on — `Change::risks`' arm.
                                                unique: ix.unique,
                                                // Dropped for good.
                                                remade: false,
                                            },
                                        );
                                    },
                                )
                                .disabled(read_only),
                            );
                        }
                        _ => {}
                    }
                }
            }
            // The fixed tail of every menu — **unless the assistant is off**,
            // when it and its separator are absent, so the menu ends where the
            // object's own actions do.
            if ai_enabled.get_untracked() {
                entries.push(MenuEntry::Separator);
                let ai = ai_send.clone();
                let prompt = menu.ai_prompt.clone();
                entries.push(MenuEntry::action_icon(
                    tr!("tree-ai-explain"),
                    (icons::SPARKLES, theme::key_foreign),
                    // Reveal, then send — as the palette's Ask AI and the grid's AI
                    // Summary already did. Without it, with the right column showing
                    // the Terminal or History (or closed), this sent the prompt into a
                    // panel the user couldn't see and read as doing nothing at all.
                    move || {
                        crate::reveal_ai_panel(right_panel);
                        (ai)(prompt.clone());
                    },
                ));
            }

            entries
        }
    });

    // **Where the menu was raised, resolved once per menu.**
    //
    // The placement closure below tracks `window_size()`, so a window resize
    // (a border drag, Win+Up) re-runs it — and it used to re-evaluate
    // `menu.at.unwrap_or_else(|| last_mouse.get_untracked())` each time, so a
    // menu raised on a row at the top of the tree teleported to wherever the
    // pointer had since wandered. Reading `last_mouse` untracked stopped a bare
    // mouse *move* from re-placing it and did nothing about a re-run driven by
    // another signal. The keyboard route was immune only because it fills `at`.
    //
    // This memo tracks `ctx` and nothing else, so the anchor is fixed when the
    // menu opens and the resize still re-runs the *flip*, which is the half
    // that should follow the window.
    let anchor = floem::reactive::create_memo(move |_| {
        ctx.with(|m| {
            m.as_ref()
                .map(|m| m.at.unwrap_or_else(|| last_mouse.get_untracked()))
        })
    });

    let render = build.clone();
    dyn_container(
        move || ctx.get(),
        move |menu| {
            let Some(menu) = menu else {
                return empty().into_any();
            };
            // Dismissal is a root-level pointer-down handler (see `workspace`); the
            // panel absorbs its own pointer-downs so it isn't closed mid-click.
            menu_panel((render)(menu), Rc::new(move || ctx.set(None)), ctx_menu_w()).into_any()
        },
    )
    // Open at the cursor, flipping to the other side of it at a window edge — the
    // same rule as the grid's menus. Without it, a right-click low in a full tree
    // ran Truncate, Drop and AI explain off the bottom of the window, with no cue
    // that they were there.
    .style(move |s| {
        let Some(menu) = ctx.get() else {
            return s;
        };
        // `at` when the opener named a place (Shift+F10, which opens at the nav
        // cursor's row), else where the pointer was when it was raised — see
        // `anchor`. Both go through the same edge-flip: a row low in the tree
        // runs its last entries off the bottom otherwise, however the menu was
        // raised.
        let Some(from) = anchor.get() else {
            return s;
        };
        let entries = (build)(menu);
        // The **drawn** height: a list longer than the window scrolls inside its
        // own panel now, so the placement must not be told it is taller than it is.
        let h = menu_drawn_height(&entries);
        // `ctx_menu_w()` is the panel's `min_width`; a long entry (a table name in
        // "Truncate <name>") draws wider, and the flip has to test what is drawn.
        let w = ctx_menu_w().max(menu_panel_width(&entries));
        let (x, y) = cursor_menu_insets(from, (w, h), window_size().get(), CURSOR_MENU_GAP);
        y.apply_y(x.apply_x(s.absolute()))
    })
}

/// The **date picker** overlay: the calendar a date field's button drops, drawn
/// at the window root so nothing clips it.
///
/// It is not a menu, so it does not go through `popup_menu` — but it lives up
/// here for the menus' reason. The field that opens it is a row in a strip at the
/// bottom of the results area, inside that strip's own scroll: a panel nested
/// under the field is clipped by both, which is what the first version did (it
/// expanded *in flow* and had to be scrolled to).
///
/// The placement is [`crate::cell_editors::calendar_insets`], and the panel's
/// size is computed rather than measured, so the edge flips are exact.
///
/// **The buffer may outlive nothing at all**: it belongs to the field, and a tab
/// switch or a closed row panel disposes it. The channel is cleared at every one
/// of those points, and this reads through `try_get` as the backstop — a
/// disposed signal closes the panel instead of panicking in a style closure.
pub(crate) fn date_pick_overlay(ui: OverlayUi) -> impl IntoView {
    let pick = ui.date_pick;
    let close: Rc<dyn Fn()> = Rc::new(move || pick.set(None));
    let close_child = close.clone();
    // Escape is answered at the window root, because a panel like this is not the
    // focused view (the field it drops from still is) — so it joins the same
    // one-slot registry every dropdown popup uses, and Escape peels it off first.
    let token = crate::widgets::popup_token();
    dyn_container(
        // Keyed on the anchor: a second field's calendar rebuilds the panel (a
        // new month, a new buffer), while a redraw of the same one does not.
        move || pick.with(|p| p.as_ref().map(|d| d.anchor)),
        move |anchor| {
            let (Some(_), Some(d)) = (anchor, pick.get_untracked()) else {
                crate::widgets::clear_open_popup(token);
                return empty().into_any();
            };
            if d.buf.try_get_untracked().is_none() {
                // The field that owns it is gone (a tab switch mid-pick).
                crate::widgets::clear_open_popup(token);
                (close_child)();
                return empty().into_any();
            }
            crate::widgets::set_open_popup(token, close_child.clone());
            crate::cell_editors::calendar_panel(d, close_child.clone())
        },
    )
    .style(move |s| {
        let Some(anchor) = pick.with(|p| p.as_ref().map(|d| d.anchor)) else {
            return s;
        };
        let (x, y) = crate::cell_editors::calendar_insets(
            anchor,
            crate::cell_editors::calendar_size(),
            window_size().get(),
        );
        y.apply_y(s.absolute().inset_left(x))
    })
}

/// Which point a cursor-anchored popup menu is placed at, across one opening.
///
/// `held` is what the previous run of the memo decided, and returning it
/// unchanged is the whole behaviour: the point is sampled **once**, when the
/// channel goes from empty to full, and kept until it empties again. `pointer`
/// is read lazily so a run that is going to keep `held` does not sample at all.
///
/// Closing forgets it, which is what makes the next opening sample afresh —
/// without that, a menu opened by the keyboard after one opened by the pointer
/// would inherit the earlier gesture's position.
fn menu_open_point(
    open: bool,
    held: Option<(f64, f64)>,
    pointer: impl FnOnce() -> (f64, f64),
) -> Option<(f64, f64)> {
    if !open {
        return None;
    }
    Some(held.unwrap_or_else(pointer))
}

/// Generic popup-menu overlay (the results-grid header/cell menus). Renders a
/// `menu_panel` from `ui.overlay.popup_menu` at the cursor, flipping the whole panel left
/// / up if it would spill past the window edge (the grid sits mid-window, unlike
/// the left-anchored schema menu). Submenus edge-flip themselves.
pub(crate) fn popup_menu_overlay(o: OverlayUi) -> impl IntoView {
    let popup = o.popup_menu;
    let last_mouse = o.last_mouse;
    let anchor = o.popup_anchor;
    let popup_width = o.popup_width;
    // **Where the menu was opened, not where the pointer is now.**
    //
    // The placement closure below tracks `window_size()` and so re-runs on any
    // resize — a Win+Up, an OS snap, a window-manager drag, none of which
    // involves a pointer-down. Its cursor arm read `last_mouse` untracked, and
    // `last_mouse` is written on *every* pointer move at the workspace root, so
    // by then it was the entry the pointer had wandered onto. The panel jumped
    // so its corner sat under the pointer, taking that entry out from under it.
    //
    // A memo, so the point is a value the style closure below *reads* and
    // tracks rather than a slot an effect writes beside it. floem_reactive
    // 0.2's memos are eager — `create_memo` computes at creation and then
    // inside an effect — so a change to the channel is seen as it is set: a
    // close followed by a reopen in one handler still resamples (the editor's
    // right-click relies on that). Keyed on open-ness alone, so a menu whose
    // entries are patched while it stands keeps the point it opened at.
    //
    // This is `CtxMenu::at`'s answer for the other channel (B16.1-L1-01),
    // reached without a fourth `PopupAnchor` variant: the anchored arms all
    // store their anchor already, and the cursor arm is the `None` case, which
    // stores nothing anywhere. Doing it here keeps all twelve openers — in ten
    // files, several with no `last_mouse` in scope — as they are.
    let open = create_memo(move |_| popup.with(|p| p.is_some()));
    let opened_at = create_memo(move |prev: Option<&Option<(f64, f64)>>| {
        menu_open_point(open.get(), prev.copied().flatten(), || {
            last_mouse.get_untracked()
        })
    });
    dyn_container(
        move || popup.get(),
        move |entries| match entries {
            None => empty().into_any(),
            Some(entries) => {
                // Width was set by the opener; an effect in `workspace` resets it to
                // the default when the popup closes, so the next menu gets 170.
                let w = popup_width.get_untracked();
                menu_panel(entries, Rc::new(move || popup.set(None)), w).into_any()
            }
        },
    )
    .style(move |s| {
        // Estimated panel height, used to place an upward edge-flip so the panel's
        // bottom lands just above the cursor. Sum per entry kind — an action row is
        // ≈30.5px (14px line + 8px padding both sides − sub-pixel), a separator is
        // ≈9px (a 1px rule + 4px margins both sides) — because counting separators
        // as full rows shoved the flipped panel tens of px too high. `+14` = the
        // panel's 6px vertical padding (both sides) + 1px border (both sides). The
        // *height* is a placement estimate, so being close matters; the width below
        // decides a flip outright, which is why it is measured from the labels.
        let Some((ph, content_w)) = popup.with(|p| {
            p.as_ref()
                .map(|e| (menu_drawn_height(e), menu_panel_width(e)))
        }) else {
            return s;
        };
        let (ww, wh) = window_size().get();
        // The width the panel will actually draw at. `popup_width` is only the
        // `min_width` the opener asked for — every row pushes past it as soon as a
        // label doesn't fit, so testing the floor flipped the grid's cell menu
        // about half a panel after it had already run off the window.
        let pw = popup_width.get().max(content_w);
        match anchor.get() {
            // Status-bar segment menu: centre the panel horizontally on the anchor's
            // x-range and sit 5px above the status bar (FOOTER_H tall at the window
            // bottom), growing upward via `inset_bottom` so we needn't know its
            // height. Clamp horizontally so it never spills past a window edge.
            Some(PopupAnchor::AboveFooter(left, right)) => {
                let cx = (left + right) / 2.0;
                let x = if ww > 1.0 {
                    (cx - pw / 2.0).clamp(0.0, (ww - pw).max(0.0))
                } else {
                    (cx - pw / 2.0).max(0.0)
                };
                s.absolute()
                    .inset_left(x)
                    // The gap above the bar is air over a bar whose own height
                    // scales — 5px over a 28px bar and 5px over a 45px one are not
                    // the same gap.
                    .inset_bottom(theme::footer_h() + theme::scaled(5.0))
            }
            // Toolbar dropdown (grid Copy): drop 5px below the icon, tucked under it
            // (left edge 40px left of the icon's right edge, so it overlaps the icon
            // like the schema/db menus); flip to right-aligned (right edge flush on
            // the icon) if it'd spill past the window's right edge, and flip upward if
            // it'd spill past the bottom. Real panel width → no drift.
            Some(PopupAnchor::BelowIcon(_left, right, bottom)) => {
                // The same registration `menu_icon_tuck` states for the SCHEMA
                // menus, and scaled for the same reason: it is measured between an
                // icon and a panel that both grow.
                let open_x = right - theme::scaled(40.0);
                let x = if ww > 1.0 && open_x + pw > ww {
                    (right - pw).max(0.0)
                } else {
                    open_x.max(0.0)
                };
                // The vertical placement goes through the shared `menu_inset`:
                // `ph` is only an estimate, so it may choose the edge and nothing
                // more. Subtracting it from the anchor put the panel's real bottom
                // wherever the estimate was wrong, and clamped a scaled menu to
                // the top of the window.
                let y = menu_inset(bottom, ph, wh, 5.0);
                y.apply_y(s.absolute().inset_left(x))
            }
            // A menu dropping from a box (an enum field, a cell open for editing):
            // **left edges flush**, so the list lines up under the value it is
            // replacing rather than under a glyph. Right-aligned at the window's
            // right edge, as the icon case is — but its vertical goes through
            // `box_menu_inset` rather than `menu_inset`: with no room below, the
            // menu opens **above the control**, not above the control's bottom
            // edge, which had it covering the field it is about (and, in the row
            // panel, the box the next click has to reach to close it).
            Some(PopupAnchor::BelowBox(left, right, top, bottom)) => {
                let x = if ww > 1.0 && left + pw > ww {
                    (right - pw).max(0.0)
                } else {
                    left.max(0.0)
                };
                let y = box_menu_inset(top, bottom, ph, wh, 2.0);
                y.apply_y(s.absolute().inset_left(x))
            }
            // Cursor menus (right-click): open at the pointer, flipping to the
            // other side of it at either edge — the shared rule, which the schema
            // tree's menu now uses too.
            None => {
                // The point the menu opened at — see `opened_at`. A resize must
                // re-clamp the panel to the new window bounds, never move it to
                // wherever the pointer has since gone.
                let Some(at) = opened_at.get() else {
                    return s;
                };
                let (x, y) = cursor_menu_insets(at, (pw, ph), (ww, wh), CURSOR_MENU_GAP);
                y.apply_y(x.apply_x(s.absolute()))
            }
        }
    })
}

/// One actionable row in the palette — a table hit, a command, a command's
/// argument option, or a live result. `activate` does the whole thing (run the
/// action and close the overlay, or transition into argument entry).
#[derive(Clone)]
struct PaletteItem {
    primary: String,
    secondary: String,
    activate: Rc<dyn Fn()>,
    /// Can this row be activated at all? `false` dims it, refuses the click, and
    /// takes it out of the arrow keys' path (`widgets::list_step_enabled`).
    ///
    /// **The palette's second answer to "unavailable", and the two are not
    /// interchangeable.** The first is *omission*: Server Activity is left out of
    /// the Toggle Panel list on an engine with no sessions, because that panel
    /// does not exist for that connection and a row for it would be a route the
    /// mouse refuses. This one is for a state the window is in right now — too
    /// narrow for the panel — where the command is real, applies to this
    /// connection, and will work again in a moment. Dropping those rows would
    /// make the list's *length* jitter as the user drags a window edge; dimming
    /// says "not now" and keeps the list still.
    ///
    /// No tooltip here, deliberately, unlike the footer's toggles: a palette row
    /// is a list item, not a control with a hover affordance, and the row it sits
    /// beside is the explanation.
    enabled: bool,
    /// The full query string Tab completes to (and the ghost previews), or `None`
    /// for free-text/search rows with nothing to complete.
    complete: Option<String>,
    /// Substring of `primary` to bold-highlight (the matched search/filter term),
    /// or `None` for rows with no meaningful match to show.
    match_term: Option<String>,
    /// A schema-style leading icon (table/column search hits); `None` for command
    /// rows, which show no icon.
    icon: Option<ResultIcon>,
    /// A trailing (right-aligned) icon glyph — the rotate-ccw-clock on search-history
    /// rows; `None` for everything else.
    right_icon: Option<&'static str>,
    /// The keyboard shortcut for this row's action, shown as a keycap at the far
    /// right — `None` when the action has no binding, which is most rows.
    ///
    /// Comes from `shortcuts::command_keys`, so it can only ever be a binding the
    /// Shortcuts modal also documents. This is where people look for a key: the
    /// palette is what they open when they can't remember one.
    ///
    /// **Set it on every row whose `primary` is the command's own label**, which
    /// means all four states an argument-command passes through as you type: the
    /// command list, the just-completed row, a valid argument, and the "enter a
    /// number" hint. Wiring only the first two made the keycap vanish the moment
    /// Tab *selected* the command — the keystroke right after the one that
    /// revealed the binding, and while the user was still reading it.
    ///
    /// The exception is an **option** row (`CmdArg::Options`), whose `primary` is
    /// the option's label — "One Dark Pro", not "Editor Theme" — and which
    /// carries none.
    ///
    /// Not because no key runs one: three of Toggle Panel's four options are
    /// byte-for-byte the Ctrl+Shift+E / Ctrl+Shift+A / Ctrl+` handlers. It is
    /// because the row's *own* label is not the command's, so a keycap on it
    /// would read as belonging to "One Dark Pro" rather than to the command it
    /// is a choice of — and there is nowhere on the row to say which. The keycap
    /// belongs where the command's name is.
    keys: Option<Cow<'static, str>>,
}

/// The schema-style leading icon for a Find-Anywhere hit — mirrors the schema
/// tree: a table/view glyph in its icon colour, or a column's type-family glyph
/// tinted by its key role (PK / FK / plain) at half alpha. The row's text keeps
/// its normal colour.
#[derive(Clone, Copy)]
enum ResultIcon {
    /// A table, view, sequence or foreign table — the glyph and tint the tree
    /// gives its row (`schema_tree::table_glyph`), so the two cannot drift.
    Relation(schemaic_core::schema::TableShape),
    Column(schemaic_core::schema::ColumnTypeClass, ColKeyRole),
    /// A PostgreSQL standalone object — enum / domain / sequence. Same glyph and
    /// same muted tint the schema tree gives its row, so the thing you found in
    /// one surface is recognisable in the other.
    Object(schemaic_core::ddl::ObjectKind),
    /// A saved snippet. The **bookmark** the panel toggle wears, so the row is
    /// recognisable as belonging to the library rather than to the database —
    /// which is the one distinction that matters in a list where everything else
    /// is a thing on the server.
    Snippet,
    /// An open query tab whose text holds the term — the file glyph the tab
    /// strip's own rows suggest.
    OpenTab,
    /// A statement from this connection's query history — a plain clock, not
    /// the rotating one, which already marks the palette's own recent
    /// searches on the empty query.
    History,
}

#[derive(Clone, Copy)]
enum ColKeyRole {
    Primary,
    Foreign,
    Plain,
}

impl ResultIcon {
    fn glyph(self) -> &'static str {
        match self {
            ResultIcon::Relation(shape) => crate::schema_tree::table_glyph(shape).0,
            ResultIcon::Column(class, _) => crate::schema_tree::column_type_icon(class),
            ResultIcon::Object(kind) => crate::schema_tree::object_icon(kind),
            ResultIcon::Snippet => icons::BOOKMARK,
            ResultIcon::OpenTab => icons::FILE,
            ResultIcon::History => icons::CLOCK,
        }
    }
    fn color(self) -> floem::peniko::Color {
        match self {
            ResultIcon::Relation(shape) => (crate::schema_tree::table_glyph(shape).1)(),
            // The tree's object rows, which are muted at the same alpha.
            ResultIcon::Object(_) => theme::text_muted().multiply_alpha(0.7),
            // The accent, and the only row here that gets it: a snippet is the
            // one result that is *yours* rather than the server's, and the
            // completion popup tints its snippet rows for the same reason.
            ResultIcon::Snippet => theme::accent(),
            // Also the user's own text, but not the accent: that is the
            // snippet's alone, and two accented kinds would mean neither.
            ResultIcon::OpenTab | ResultIcon::History => theme::text_muted(),
            ResultIcon::Column(_, role) => {
                let base = match role {
                    ColKeyRole::Primary => theme::key_primary(),
                    ColKeyRole::Foreign => theme::key_foreign(),
                    ColKeyRole::Plain => theme::text(),
                };
                base.multiply_alpha(0.5)
            }
        }
    }
}

/// The result icon for a table/view (schema-tree parity).
fn table_result_icon(t: &schemaic_core::schema::TableInfo) -> ResultIcon {
    ResultIcon::Relation(t.shape())
}

/// The result icon for a column: its type family, tinted by key role (PK / FK /
/// plain) — mirrors the schema tree.
fn column_result_icon(
    t: &schemaic_core::schema::TableInfo,
    c: &schemaic_core::schema::ColumnInfo,
) -> ResultIcon {
    let role = if c.primary_key {
        ColKeyRole::Primary
    } else if t.fk_for_column(&c.name).is_some() {
        ColKeyRole::Foreign
    } else {
        ColKeyRole::Plain
    };
    ResultIcon::Column(
        schemaic_core::schema::classify_column_type(&c.type_name),
        role,
    )
}

/// May this object be a Find-Anywhere result at all?
///
/// The **one** gate, asked by both producers — a fresh search ([`schema_hits`])
/// and a remembered one ([`lookup_object`]) — because a palette row's whole
/// activation is `open_for_object`, and that is guarded by `is_editable_object`
/// at every schema-tree call site. Asking the editor's own predicate rather than
/// re-spelling it as `!is_internal()` is what keeps the two from drifting if
/// another kind of object ever becomes non-editable.
///
/// It has to be asked on the history path too, not just on the search that
/// created the entry: a `serial`'s sequence is an ordinary object and a fine
/// result, but migrating its column to an identity column makes that same
/// sequence internal, and the remembered row would otherwise open an editor whose
/// only irreversible action the server refuses.
fn is_palette_target(o: &schemaic_core::schema::ObjectItem) -> bool {
    crate::object_editor::is_editable_object(o)
}

/// Which of the three things in [`schemaic_core::schema::TableShape`] the object
/// is, as far as the loaded schema knows.
///
/// [`TableShape::Table`](schemaic_core::schema::TableShape::Table) when the
/// schema hasn't loaded, which is the same answer the table arm's own `is_view`
/// gave in that state: nothing is known to be anything else, and the entries
/// that follow are already disabled for want of columns.
fn source_shape(
    db_nodes: RwSignal<Vec<ConnNode>>,
    source: &schemaic_core::schema::TableSource,
) -> schemaic_core::schema::TableShape {
    db_nodes.with_untracked(|nodes| {
        nodes
            .iter()
            .find(|n| n.database == source.database)
            .and_then(|n| match n.schema.get_untracked() {
                SchemaState::Loaded(db) => db
                    .tables
                    .iter()
                    .find(|t| {
                        t.name == source.table && t.schema.as_deref() == source.schema.as_deref()
                    })
                    .map(|t| t.shape()),
                _ => None,
            })
            .unwrap_or_default()
    })
}

/// Resolve a remembered object (a search-history entry) against the live schema.
/// `None` if the database isn't loaded, the object is gone, or it is no longer
/// something the palette may offer — a history row that resolves to nothing is
/// dropped rather than shown, since its whole activation is "open the editor on
/// *this* object".
fn lookup_object(
    db_nodes: RwSignal<Vec<ConnNode>>,
    database: &str,
    schema: Option<&str>,
    kind: schemaic_core::ddl::ObjectKind,
    name: &str,
) -> Option<schemaic_core::schema::ObjectItem> {
    db_nodes.with_untracked(|nodes| {
        let node = nodes.iter().find(|n| n.database == database)?;
        let SchemaState::Loaded(s) = node.schema.get_untracked() else {
            return None;
        };
        palette_object(&s, schema, kind, name)
    })
}

/// The palette's answer for one object: it, or `None` when the database has no
/// such object **or** it isn't a destination.
///
/// Split out from [`lookup_object`] purely so the gate has a test. Deleting the
/// `is_palette_target` filter — which is what this whole rule exists to keep —
/// left `cargo test --workspace` green: the regression tests called the
/// predicate directly, and nothing reached the site that applies it.
///
/// The **search-history** path is where it matters. A `serial`'s sequence is an
/// ordinary object and a legitimate result, so it can be remembered; migrating
/// its column to an identity column makes that same sequence *internal*, and
/// only this second gate stops the remembered row from opening an editor the
/// server would refuse.
fn palette_object(
    s: &schemaic_core::schema::DbSchema,
    schema: Option<&str>,
    kind: schemaic_core::ddl::ObjectKind,
    name: &str,
) -> Option<schemaic_core::schema::ObjectItem> {
    s.find_object(schema, kind, name).filter(is_palette_target)
}

/// Build one object result row: records the activation to search history, then
/// opens the object editor — the same action the schema tree's row takes on Enter
/// or a double-click.
#[allow(clippy::too_many_arguments)]
fn object_result_item(
    database: String,
    item: schemaic_core::schema::ObjectItem,
    history: bool,
    match_term: Option<String>,
    active_conn: RwSignal<u64>,
    search_history: RwSignal<Vec<schemaic_core::search_history::SearchEntry>>,
    open_object: Rc<dyn Fn(String, schemaic_core::schema::ObjectItem)>,
    close: Rc<dyn Fn()>,
) -> PaletteItem {
    let kind = item.kind();
    // Qualified outside `public`, exactly as a table hit is, so two same-named
    // types in two namespaces are distinguishable in the list.
    let primary = schemaic_core::schema::display_name(item.schema(), item.name());
    // The kind rides in the secondary line because a type and a table may share a
    // name — without it the two rows would read identically.
    let secondary = format!("{database} · {}", crate::i18n::object_kind(kind));
    let name = item.name().to_string();
    let schema = item.schema().map(str::to_string);
    // Tab-completion inserts the bare name — the qualifier isn't what you're
    // typing to search for, the same call the table rows make.
    let complete = name.clone();
    PaletteItem {
        primary,
        secondary,
        enabled: true,
        activate: Rc::new(move || {
            search_history.update(|v| {
                schemaic_core::search_history::push(
                    v,
                    schemaic_core::search_history::SearchEntry {
                        conn_id: active_conn.get_untracked(),
                        database: database.clone(),
                        schema: schema.clone(),
                        table: name.clone(),
                        column: None,
                        object: Some(schemaic_core::search_history::ObjectTag::of(kind)),
                    },
                );
            });
            (open_object)(database.clone(), item.clone());
            (close)();
        }),
        complete: Some(complete),
        match_term,
        icon: Some(ResultIcon::Object(kind)),
        right_icon: history.then_some(icons::ROTATE_CCW_CLOCK),
        // A schema hit is a place, not an action — nothing binds a key to it.
        keys: None,
    }
}

/// Re-derive a history entry's icon from the live schema (its type/key info isn't
/// persisted). `None` if the schema isn't loaded or the table/column is gone.
fn lookup_result_icon(
    db_nodes: RwSignal<Vec<ConnNode>>,
    source: &TableSource,
    column: Option<&str>,
) -> Option<ResultIcon> {
    db_nodes.with_untracked(|nodes| {
        let node = nodes.iter().find(|n| n.database == source.database)?;
        let SchemaState::Loaded(schema) = node.schema.get_untracked() else {
            return None;
        };
        let t = schema.find_table(source.schema.as_deref(), &source.table)?;
        match column {
            None => Some(table_result_icon(t)),
            Some(col) => t
                .columns
                .iter()
                .find(|c| c.name == col)
                .map(|c| column_result_icon(t, c)),
        }
    })
}

/// Build one search/history result row: records the activation to search history
/// (bubbling it to the top), then opens the table — selecting + scrolling to the
/// column for a column hit (same as a schema-tree column double-click). `history`
/// adds the trailing rotate-ccw-clock marker.
#[allow(clippy::too_many_arguments)]
fn search_result_item(
    source: TableSource,
    column: Option<String>,
    left_icon: Option<ResultIcon>,
    history: bool,
    match_term: Option<String>,
    active_conn: RwSignal<u64>,
    search_history: RwSignal<Vec<schemaic_core::search_history::SearchEntry>>,
    open_table: Rc<dyn Fn(TableSource)>,
    open_table_col: Rc<dyn Fn(TableSource, String)>,
    close: Rc<dyn Fn()>,
) -> PaletteItem {
    // The table reads `sales.orders` outside `public`, so two same-named tables
    // in one database are distinguishable in the result list.
    let table = source.display();
    let primary = match &column {
        Some(c) => format!("{table}.{c}"),
        None => table.clone(),
    };
    // Tab-completion inserts the bare name — the qualifier isn't what you're
    // typing to search for.
    let complete = column.clone().unwrap_or_else(|| source.table.clone());
    PaletteItem {
        primary,
        secondary: source.database.clone(),
        enabled: true,
        activate: Rc::new(move || {
            search_history.update(|v| {
                schemaic_core::search_history::push(
                    v,
                    schemaic_core::search_history::SearchEntry {
                        conn_id: active_conn.get_untracked(),
                        database: source.database.clone(),
                        schema: source.schema.clone(),
                        table: source.table.clone(),
                        column: column.clone(),
                        object: None,
                    },
                );
            });
            match &column {
                Some(c) => (open_table_col)(source.clone(), c.clone()),
                None => (open_table)(source.clone()),
            }
            (close)();
        }),
        complete: Some(complete),
        match_term,
        icon: left_icon,
        right_icon: history.then_some(icons::ROTATE_CCW_CLOCK),
        // A schema hit is a place, not an action — nothing binds a key to it.
        keys: None,
    }
}

/// Build one **body** hit's row ([`BodyFindHit`]): the object, and on the
/// secondary line what it is and the line the term was found on.
///
/// Activation is borrowed whole from the row builder that already opens that
/// kind of object — a view from [`search_result_item`], a routine or event
/// from [`object_result_item`] — so a body hit records the same history entry
/// and opens the same thing its name row would. A trigger has no row of its
/// own anywhere in the palette, so it opens, and is remembered as, the table
/// it fires on.
///
/// No `match_term`: the bold highlight is drawn on the primary line, and the
/// name there is precisely what did not match.
#[allow(clippy::too_many_arguments)]
fn body_result_item(
    b: BodyFindHit,
    active_conn: RwSignal<u64>,
    search_history: RwSignal<Vec<schemaic_core::search_history::SearchEntry>>,
    open_table: Rc<dyn Fn(TableSource)>,
    open_table_col: Rc<dyn Fn(TableSource, String)>,
    open_object: Rc<dyn Fn(String, schemaic_core::schema::ObjectItem)>,
    close: Rc<dyn Fn()>,
) -> PaletteItem {
    use schemaic_core::body_search::BodyOwner;
    use schemaic_core::schema::ObjectItem;
    let BodyFindHit {
        database,
        hit,
        icon,
    } = b;
    let db = database.clone();
    let table_row = |source: TableSource| {
        search_result_item(
            source,
            None,
            Some(icon),
            false,
            None,
            active_conn,
            search_history,
            open_table.clone(),
            open_table_col.clone(),
            close.clone(),
        )
    };
    let object_row = |item: ObjectItem| {
        object_result_item(
            database.clone(),
            item,
            false,
            None,
            active_conn,
            search_history,
            open_object.clone(),
            close.clone(),
        )
    };
    let (mut row, what) = match hit.owner {
        BodyOwner::View { schema, name } => (
            table_row(TableSource::new(database.clone(), schema, name)),
            tr!("palette-row-view-body"),
        ),
        BodyOwner::Routine(r) => {
            let item = ObjectItem::Routine(r);
            let what = tr!(
                "palette-row-body",
                kind = crate::i18n::object_kind(item.kind())
            );
            (object_row(item), what)
        }
        BodyOwner::Event(e) => {
            let item = ObjectItem::Event(e);
            let what = tr!(
                "palette-row-body",
                kind = crate::i18n::object_kind(item.kind())
            );
            (object_row(item), what)
        }
        BodyOwner::Trigger {
            schema,
            table,
            name,
        } => {
            let source = TableSource::new(database.clone(), schema, table);
            let what = tr!("palette-row-trigger-on", table = source.display());
            let mut row = table_row(source);
            row.primary = name.clone();
            row.complete = Some(name);
            (row, what)
        }
    };
    row.secondary = format!("{db} · {what} · {}", hit.snippet);
    row.icon = Some(icon);
    row
}

/// Render `primary` with the first case-insensitive occurrence of `term` bolded +
/// tinted (`match_highlight`). Plain text when there's no term / no match.
/// How far a row that cannot be activated is faded.
///
/// Applied to whatever colour each cell already chose rather than replacing it,
/// so a matched substring stays recognisably the highlight colour — just dimmer —
/// and the row still reads as *this* row. Floem 0.2 has no opacity property, so
/// there is no way to fade the row as a unit; every cell carries the same factor.
///
/// Lighter than the 0.3 the footer's disabled glyphs use, because this fades
/// **text**, which stops being readable well before an icon stops being
/// recognisable.
const ROW_DEAD_ALPHA: f32 = 0.4;

fn highlighted_primary(primary: &str, term: &Option<String>, live: bool) -> AnyView {
    let fade = move |c: floem::peniko::Color| {
        if live {
            c
        } else {
            c.multiply_alpha(ROW_DEAD_ALPHA)
        }
    };
    // The text either side of the match may shrink to a `…`, and so may the
    // whole: an option's label can be a statement the width of a script (Go to
    // Statement), and a row that cannot shrink ran past the palette's edge. The
    // match itself never shrinks — shrinking all three alike collapsed a hit
    // deep in a statement to `c…`, which hid the one part the row is showing.
    let seg = move |t: &str, hit: bool| {
        text(t.to_string()).style(move |s| {
            let s = s.font_size(theme::scaled_font(14.0));
            let s = if hit {
                s.flex_shrink(0.0_f32)
            } else {
                s.min_width(0.0).text_ellipsis()
            };
            if hit {
                s.color(fade(theme::match_highlight())).font_bold()
            } else {
                s.color(fade(theme::text()))
            }
        })
    };
    let m = term.as_deref().filter(|t| !t.is_empty()).and_then(|t| {
        schemaic_core::text_ops::find_matches(primary, t)
            .first()
            .map(|&s| (s, s + t.len()))
    });
    match m {
        Some((start, end)) => h_stack((
            seg(&primary[..start], false),
            seg(&primary[start..end], true),
            seg(&primary[end..], false),
        ))
        .style(|s| s.flex_row().items_center().min_width(0.0))
        .into_any(),
        None => seg(primary, false).into_any(),
    }
}

/// `() -> [(value, label)]` — an argument-command's choice list.
type OptionsFn = Rc<dyn Fn() -> Vec<(String, String)>>;
/// `value -> can it be taken right now` — an option list's availability probe.
type LiveFn = Rc<dyn Fn(&str) -> bool>;
/// `arg -> rows` — a free-text command's live results.
type ItemsFn = Rc<dyn Fn(&str) -> Vec<PaletteItem>>;

/// Does an option row stand for the typed argument `a` (already lowercased)?
/// Its label always counts, and its value only when the list is `keyed`.
fn option_kept(value: &str, label: &str, a: &str, keyed: bool) -> bool {
    a.is_empty() || label.to_lowercase().contains(a) || (keyed && value.to_lowercase().contains(a))
}

/// How a command consumes its argument. Every `run`/action closure already closes
/// the overlay, so `build_items` doesn't add that itself.
enum CmdArg {
    /// No argument — runs on Enter.
    Instant(Rc<dyn Fn()>),
    /// Pick one of `(value, label)`; `run(value)`.
    ///
    /// `live` answers "can this option be taken *right now*" — `None` when
    /// nothing about the list can go temporarily unavailable, which is every
    /// command but Toggle Panel. A `false` row is dimmed and skipped rather than
    /// dropped; see `PaletteItem::enabled` for why this is not the same as
    /// leaving the option out of `list` in the first place.
    ///
    /// `keyed` says whether a value is a **word worth typing** — an English
    /// config key (`ai`, `tabs`, `one-dark-pro`), matched beside the label so
    /// `>toggle panel ai` works in every language — or an opaque id (a byte
    /// offset, a ring index, a connection id) that only the label may match.
    /// Matching an id let `>go to statement 40` keep the statement at byte
    /// offset 40 first, and Enter jumped there; see [`option_kept`].
    Options {
        list: OptionsFn,
        run: Rc<dyn Fn(String)>,
        live: Option<LiveFn>,
        keyed: bool,
    },
    /// A number clamped to `[min, max]`; `run(n)`. `empty` handles a missing arg.
    Number {
        min: i64,
        max: i64,
        run: Rc<dyn Fn(i64)>,
        empty: Option<Rc<dyn Fn()>>,
    },
    /// Free text → its own result rows (a live search, or a single confirm row).
    Text(ItemsFn),
}

/// A command-palette entry: `label`/`hint` in the interface's language, and two
/// names the pure parser matches (see `schemaic_core::palette`).
///
/// **The name typed is the label lowercased** ([`Command::name`]), because Tab
/// completion types the label into the box the user is looking at. "Ask AI"
/// that completed to `>ai` read as the palette having chosen a different
/// command.
///
/// **`id` is the English name, and matches in every language** — what
/// someone who learned the palette in English, or follows an English page,
/// types into a German one, as VS Code's translated palette also accepts. It is
/// also what the rest of the code knows a command by (`COMMAND_KEYS`, the
/// filters below that drop one), so nothing keys on a translated string.
/// [`assert_names_match_labels`] holds it to the English label.
struct Command {
    id: &'static str,
    label: String,
    hint: String,
    arg: CmdArg,
}

impl Command {
    fn takes_arg(&self) -> bool {
        !matches!(self.arg, CmdArg::Instant(_))
    }

    /// The name the parser matches in the interface's language.
    fn name(&self) -> String {
        self.label.to_lowercase()
    }

    /// Every name this command answers to: its label's and its English one —
    /// the same string in English, so listed once.
    fn names(&self) -> Vec<String> {
        let name = self.name();
        if name == self.id {
            vec![name]
        } else {
            vec![name, self.id.to_string()]
        }
    }

    /// Is `name` (as the parser returned it) one of this command's names?
    fn is_named(&self, name: &str) -> bool {
        self.id == name || self.name() == name
    }
}

/// Enforce [`Command`]'s name/label rule over a built registry.
///
/// A `debug_assert` rather than a unit test because the registry can only be
/// built from a live [`Ui`]: it fires the first time the palette opens on a dev
/// build, which is where a new command is written. Also checks the invariant
/// `schemaic_core::palette::parse` documents but cannot verify from inside — no
/// argument-command name may be a word-prefix of another command's name, in
/// either language, or the longer one becomes unreachable. That covers instant
/// commands too: typing all of `verlauf leeren` would otherwise resolve to the
/// argument-command `verlauf` with the argument `leeren`.
///
/// And the half of the keycap mapping that no static test can reach: only a
/// built registry can say whether `shortcuts::COMMAND_KEYS`' *names* still
/// name anything. A renamed command would otherwise drop its keycap in
/// silence.
fn assert_names_match_labels(cmds: &[Command]) {
    for (name, keys) in crate::shortcuts::COMMAND_KEYS {
        debug_assert!(
            cmds.iter().any(|c| c.id == *name),
            "shortcuts::COMMAND_KEYS maps {name:?} to {keys:?}, but no palette \
             command is called that — it was renamed, and the keycap silently \
             stopped showing"
        );
    }
    // The id is the English label lowercased — checkable only while the
    // interface is drawn in English, which is every dev build by default.
    if crate::i18n::active() == schemaic_core::locale::UiLanguage::EnGb {
        for c in cmds {
            debug_assert_eq!(
                c.id,
                c.name(),
                "a palette command's id must be its English label lowercased — \
                 it is the name English matches"
            );
        }
    }
    for a in cmds.iter().filter(|c| c.takes_arg()) {
        for b in cmds {
            for a_name in a.names() {
                for b_name in b.names() {
                    debug_assert!(
                        std::ptr::eq(a, b) || !b_name.starts_with(&format!("{a_name} ")),
                        "argument-command `{a_name}` is a word-prefix of `{b_name}`, \
                         which the parser can never reach"
                    );
                }
            }
        }
    }
}

/// Build the command registry. Every action closure captures `close` and closes
/// the overlay when it runs.
fn palette_commands(ui: &Ui, close: Rc<dyn Fn()>) -> Vec<Command> {
    let tabs = ui.tabs_ui.tabs;
    let active = ui.tabs_ui.active;
    let add_tab = ui.tab_actions.add_tab.clone();
    let close_tab = ui.tab_actions.close_tab.clone();
    let duplicate_tab = ui.tab_actions.duplicate_tab.clone();
    let open_sql_file = ui.tab_actions.open_sql_file.clone();
    let open_data_file = ui.conn_actions.open_data_file.clone();
    let save_sql_file = ui.tab_actions.save_sql_file.clone();
    let save_sql_file_as = ui.tab_actions.save_sql_file_as.clone();
    let run_all = ui.tab_actions.run_all.clone();
    let schema_visible = ui.layout.schema_visible;
    let right_panel = ui.layout.right_panel;
    let editor_font = ui.layout.editor_font;
    let soft_tabs = ui.layout.soft_tabs;
    let tab_width = ui.layout.tab_width;
    let word_wrap = ui.layout.word_wrap;
    let show_whitespace = ui.layout.show_whitespace;
    let indent_guides = ui.layout.indent_guides;
    let ui_theme = ui.layout.ui_theme;
    let editor_theme = ui.layout.editor_theme;
    let connections = ui.conn.connections;
    let active_conn = ui.conn.active_conn;
    let switch_conn = ui.conn_actions.switch_conn.clone();
    let entries = ui.history.entries;
    let hist_open = ui.history_actions.open.clone();
    let hist_clear = ui.history_actions.clear.clone();
    let ai_send = ui.ai_actions.send.clone();
    let ai_enabled = ui.ai.enabled;
    let term_input = ui.term_actions.input.clone();

    // The active tab (Copy) — for query-scoped commands.
    let active_tab = move || {
        let id = active.get_untracked();
        tabs.with_untracked(|v| v.iter().find(|t| t.id == id).copied())
    };
    // An instant command whose action `f` runs then closes the overlay.
    let instant = |f: Rc<dyn Fn()>, close: &Rc<dyn Fn()>| {
        let close = close.clone();
        CmdArg::Instant(Rc::new(move || {
            (f)();
            (close)();
        }))
    };

    let mut cmds = vec![
        Command {
            id: "toggle panel",
            label: tr!("palette-toggle-panel"),
            hint: tr!("palette-toggle-panel-hint"),
            arg: CmdArg::Options {
                // Panel keys (`ai`, `schema`) are English words.
                keyed: true,
                // **The window is too narrow for that panel right now.** Dimmed
                // and skipped rather than dropped: this state changes as the user
                // drags a window edge, and a list whose *length* jitters mid-drag
                // is worse than one whose rows grey out. Reads the same two
                // predicates the footer's toggles do, so the palette and the
                // status bar can never offer different answers — and the schema
                // tree's breakpoint is the narrower of the two, so in the band
                // between them "Schema" stands while the other four are dim.
                live: Some(Rc::new(|v: &str| {
                    if v == "schema" {
                        schema_panel_allowed()
                    } else {
                        right_panel_allowed()
                    }
                })),
                // Built when the palette opens, not once: Server Activity is
                // offered only on an engine that has sessions, which is the same
                // answer the footer's dimmed toggle gives. Listing it on a SQLite
                // connection would hand the keyboard a route the mouse refuses —
                // and note this is *omission*, a different answer from `live`'s
                // dimming, because that one is permanent for the connection.
                list: Rc::new(move || {
                    // The value stays English, and the filter matches it as
                    // well as the label, so `>toggle panel ai` works in German.
                    let mut list = vec![
                        ("schema", tr!("palette-panel-schema")),
                        ("ai", tr!("palette-panel-ai")),
                        ("terminal", tr!("palette-panel-terminal")),
                        ("history", tr!("palette-panel-history")),
                    ];
                    let cid = active_conn.get_untracked();
                    let has_sessions = connections.with_untracked(|cs| {
                        cs.iter().find(|c| c.id == cid).is_some_and(|c| {
                            schemaic_core::activity::supports_activity(
                                schemaic_core::intel::SqlDialect::from_db_type(&c.db_type),
                            )
                        })
                    });
                    if has_sessions {
                        list.push(("activity", tr!("palette-panel-activity")));
                    }
                    list.into_iter().map(|(v, l)| (v.to_string(), l)).collect()
                }),
                run: {
                    let close = close.clone();
                    Rc::new(move |v: String| {
                        match v.as_str() {
                            "schema" => {
                                if schema_panel_allowed() {
                                    schema_visible.update(|s| *s = !*s);
                                }
                            }
                            other => {
                                if right_panel_allowed() {
                                    let target = match other {
                                        "terminal" => RightPanel::Terminal,
                                        "history" => RightPanel::History,
                                        "snippets" => RightPanel::Snippets,
                                        "activity" => RightPanel::Activity,
                                        _ => RightPanel::Ai,
                                    };
                                    right_panel.update(|p| {
                                        *p = if *p == target {
                                            RightPanel::None
                                        } else {
                                            target
                                        }
                                    });
                                }
                            }
                        }
                        (close)();
                    })
                },
            },
        },
        Command {
            id: "new tab",
            label: tr!("palette-new-tab"),
            hint: String::new(),
            arg: instant(add_tab.clone(), &close),
        },
        Command {
            id: "export settings",
            label: tr!("palette-export-settings"),
            hint: String::new(),
            arg: instant(ui.export_settings.clone(), &close),
        },
        Command {
            id: "import settings",
            label: tr!("palette-import-settings"),
            hint: String::new(),
            arg: instant(ui.import_settings.clone(), &close),
        },
        Command {
            id: "duplicate tab",
            label: tr!("palette-duplicate-tab"),
            hint: String::new(),
            arg: instant(
                {
                    let dup = duplicate_tab.clone();
                    Rc::new(move || {
                        if let Some(t) = active_tab() {
                            (dup)(t.id);
                        }
                    })
                },
                &close,
            ),
        },
        Command {
            id: "close tab",
            label: tr!("palette-close-tab"),
            hint: String::new(),
            arg: instant(
                {
                    let close_tab = close_tab.clone();
                    Rc::new(move || {
                        if let Some(t) = active_tab() {
                            (close_tab)(t.id);
                        }
                    })
                },
                &close,
            ),
        },
        // Ctrl+Shift+T reopens the most recent; this lists the active
        // connection's closed tabs — the ring outlives a restart while
        // "restore tabs" is on — to pick an older one.
        Command {
            id: "reopen closed tab",
            label: tr!("palette-reopen-closed-tab"),
            hint: tr!("palette-reopen-closed-tab-hint"),
            arg: CmdArg::Options {
                live: None,
                // Ring indices.
                keyed: false,
                list: ui.tab_actions.closed_tabs_list.clone(),
                run: {
                    let close = close.clone();
                    let reopen = ui.tab_actions.reopen_closed_at.clone();
                    Rc::new(move |v: String| {
                        if let Ok(at) = v.parse::<usize>() {
                            (reopen)(at);
                        }
                        (close)();
                    })
                },
            },
        },
        // The file group, right after the tab lifecycle it belongs to: a tab is
        // where a `.sql` file is opened into and saved from.
        Command {
            id: "open file",
            label: tr!("palette-open-file"),
            hint: tr!("palette-open-file-hint"),
            arg: instant(open_sql_file.clone(), &close),
        },
        Command {
            id: "open data file",
            label: tr!("palette-open-data-file"),
            hint: tr!("palette-open-data-file-hint"),
            arg: instant(open_data_file.clone(), &close),
        },
        Command {
            id: "save file",
            label: tr!("palette-save-file"),
            hint: String::new(),
            arg: instant(
                {
                    let save = save_sql_file.clone();
                    Rc::new(move || {
                        if let Some(t) = active_tab() {
                            (save)(t.id);
                        }
                    })
                },
                &close,
            ),
        },
        Command {
            id: "save file as",
            label: tr!("palette-save-file-as"),
            hint: String::new(),
            arg: instant(
                {
                    let save_as = save_sql_file_as.clone();
                    Rc::new(move || {
                        if let Some(t) = active_tab() {
                            (save_as)(t.id);
                        }
                    })
                },
                &close,
            ),
        },
        Command {
            id: "next tab",
            label: tr!("palette-next-tab"),
            hint: String::new(),
            arg: instant(
                Rc::new(move || cycle_tab(tabs, active, active_conn, 1)),
                &close,
            ),
        },
        Command {
            id: "previous tab",
            label: tr!("palette-previous-tab"),
            hint: String::new(),
            arg: instant(
                Rc::new(move || cycle_tab(tabs, active, active_conn, -1)),
                &close,
            ),
        },
        Command {
            id: "format code",
            label: tr!("palette-format-code"),
            hint: String::new(),
            // Ask the editor pane to do it, don't reformat the text here. This
            // command used to run `sqlfmt` itself and write the result into
            // `t.query` — where nothing ever read it, because the mounted editor
            // owns its document and the next keystroke pushed the unformatted
            // text back over the signal. `format_req` reaches the same
            // `format_editor` Ctrl+Alt+L uses, which lands one undoable edit and
            // keeps the caret. (It also takes the indent settings from the
            // editor's own theme globals, so nothing here needs them.)
            arg: instant(
                Rc::new(move || {
                    if let Some(t) = active_tab() {
                        t.format_req.set(Some(crate::editor_pane::FormatReq::Code));
                    }
                }),
                &close,
            ),
        },
        // The editor menu's in-place entries, at the caret — through the
        // same request, so the palette cannot drift from the menu.
        Command {
            id: "format statement",
            label: tr!("palette-format-statement"),
            hint: tr!("palette-format-statement-hint"),
            arg: instant(
                Rc::new(move || {
                    if let Some(t) = active_tab() {
                        t.format_req
                            .set(Some(crate::editor_pane::FormatReq::Statement));
                    }
                }),
                &close,
            ),
        },
        Command {
            id: "make single line",
            label: tr!("palette-make-single-line"),
            hint: tr!("palette-make-single-line-hint"),
            arg: instant(
                Rc::new(move || {
                    if let Some(t) = active_tab() {
                        t.format_req
                            .set(Some(crate::editor_pane::FormatReq::SingleLine));
                    }
                }),
                &close,
            ),
        },
        Command {
            id: "run",
            label: tr!("palette-run"),
            hint: tr!("palette-run-hint"),
            arg: instant(
                Rc::new(move || {
                    if let Some(t) = active_tab() {
                        let q = t.query.get_untracked();
                        let dialect = connections
                            .with_untracked(|cs| {
                                cs.iter()
                                    .find(|c| c.id == t.conn_id.get_untracked())
                                    .map(|c| {
                                        schemaic_core::intel::SqlDialect::from_db_type(&c.db_type)
                                    })
                            })
                            .unwrap_or_default();
                        // What Run Everything sends, not the ranges: a range
                        // keeps a `DELIMITER` terminator (`END$$`) and has no
                        // blank-line cut for a script written without `;`.
                        let stmts = schemaic_core::sql::run_everything_statements(&q, dialect);
                        if !stmts.is_empty() {
                            (run_all)(stmts);
                        }
                    }
                }),
                &close,
            ),
        },
        Command {
            id: "go to line",
            label: tr!("palette-go-to-line"),
            hint: tr!("palette-go-to-line-hint"),
            arg: CmdArg::Number {
                min: 1,
                max: i64::MAX,
                run: {
                    let close = close.clone();
                    Rc::new(move |n: i64| {
                        if let Some(t) = active_tab()
                            && let Some(off) = schemaic_core::text_ops::offset_of_line(
                                &t.query.get_untracked(),
                                n as usize,
                            )
                        {
                            t.jump_offset.set(Some(off));
                        }
                        (close)();
                    })
                },
                // No number → open the editor's Go-to-line popup.
                empty: Some({
                    let close = close.clone();
                    Rc::new(move || {
                        if let Some(t) = active_tab() {
                            t.goto_open.set(true);
                        }
                        (close)();
                    })
                }),
            },
        },
        // The script's outline (`sql::outline`): every statement of the active
        // tab, by line and as its code reads, and the pick jumps there — a
        // long script's `CREATE`s, temp tables and `WITH`s found by typing.
        Command {
            id: "go to statement",
            label: tr!("palette-go-to-statement"),
            hint: tr!("palette-search-hint"),
            arg: CmdArg::Options {
                // Byte offsets.
                keyed: false,
                list: Rc::new(move || {
                    let Some(t) = active_tab() else {
                        return Vec::new();
                    };
                    let dialect = connections
                        .with_untracked(|cs| {
                            cs.iter()
                                .find(|c| c.id == t.conn_id.get_untracked())
                                .map(|c| schemaic_core::intel::SqlDialect::from_db_type(&c.db_type))
                        })
                        .unwrap_or_default();
                    t.query.with_untracked(|q| {
                        schemaic_core::sql::outline(q, dialect)
                            .into_iter()
                            .map(|(at, line, label)| (at.to_string(), format!("{line}: {label}")))
                            .collect()
                    })
                }),
                run: {
                    let close = close.clone();
                    Rc::new(move |at: String| {
                        if let Some(t) = active_tab()
                            && let Ok(off) = at.parse::<usize>()
                        {
                            t.jump_offset.set(Some(off));
                        }
                        (close)();
                    })
                },
                live: None,
            },
        },
        Command {
            id: "history",
            label: tr!("palette-history"),
            hint: tr!("palette-search-hint"),
            arg: CmdArg::Text({
                let close = close.clone();
                Rc::new(move |arg: &str| {
                    let conn = active_conn.get_untracked();
                    entries.with_untracked(|v| {
                        v.iter()
                            .filter(|e| {
                                e.conn_id == conn && schemaic_core::history::matches_query(e, arg)
                            })
                            .take(50)
                            .map(|e| {
                                let entry = e.clone();
                                let hist_open = hist_open.clone();
                                let close = close.clone();
                                PaletteItem {
                                    primary: schemaic_core::history::preview(&entry.sql),
                                    secondary: entry.database.clone().unwrap_or_default(),
                                    enabled: true,
                                    activate: Rc::new(move || {
                                        (hist_open)(entry.clone());
                                        (close)();
                                    }),
                                    complete: None,
                                    match_term: Some(arg.to_string()),
                                    icon: None,
                                    right_icon: None,
                                    keys: None,
                                }
                            })
                            .collect()
                    })
                })
            }),
        },
        Command {
            id: "clear history",
            label: tr!("palette-clear-history"),
            hint: tr!("palette-clear-history-hint"),
            arg: instant(hist_clear.clone(), &close),
        },
        Command {
            id: "ask ai",
            label: tr!("palette-ask-ai"),
            hint: tr!("palette-ask-ai-hint"),
            arg: CmdArg::Text({
                let close = close.clone();
                Rc::new(move |arg: &str| {
                    let arg = arg.trim();
                    if arg.is_empty() {
                        return vec![hint_item(
                            &tr!("palette-ask-ai"),
                            &tr!("palette-ask-ai-empty"),
                            None,
                        )];
                    }
                    let prompt = arg.to_string();
                    let ai_send = ai_send.clone();
                    let close = close.clone();
                    vec![PaletteItem {
                        primary: tr!("palette-ask-ai"),
                        secondary: prompt.clone(),
                        enabled: true,
                        activate: Rc::new(move || {
                            crate::reveal_ai_panel(right_panel);
                            (ai_send)(prompt.clone());
                            (close)();
                        }),
                        complete: None,
                        match_term: None,
                        icon: None,
                        right_icon: None,
                        keys: None,
                    }]
                })
            }),
        },
        Command {
            id: "terminal",
            label: tr!("palette-terminal"),
            hint: tr!("palette-terminal-hint"),
            arg: CmdArg::Text({
                let close = close.clone();
                Rc::new(move |arg: &str| {
                    let arg = arg.trim();
                    if arg.is_empty() {
                        return vec![hint_item(
                            &tr!("palette-run-in-terminal"),
                            &tr!("palette-terminal-empty"),
                            None,
                        )];
                    }
                    let cmd = arg.to_string();
                    let term_input = term_input.clone();
                    let close = close.clone();
                    vec![PaletteItem {
                        primary: tr!("palette-run-in-terminal"),
                        secondary: cmd.clone(),
                        enabled: true,
                        activate: Rc::new(move || {
                            crate::reveal_panel(right_panel, RightPanel::Terminal);
                            (term_input)(format!("{cmd}\r").into_bytes());
                            (close)();
                        }),
                        complete: None,
                        match_term: None,
                        icon: None,
                        right_icon: None,
                        keys: None,
                    }]
                })
            }),
        },
        Command {
            id: "ui theme",
            label: tr!("palette-ui-theme"),
            hint: tr!("palette-ui-theme-hint"),
            arg: CmdArg::Options {
                live: None,
                keyed: true,
                list: Rc::new(|| {
                    theme::UiThemeKind::ALL
                        .into_iter()
                        .map(|k| (k.key().to_string(), k.label().to_string()))
                        .collect()
                }),
                run: {
                    let close = close.clone();
                    Rc::new(move |v: String| {
                        ui_theme.set(theme::UiThemeKind::from_key(&v));
                        (close)();
                    })
                },
            },
        },
        Command {
            id: "editor theme",
            label: tr!("palette-editor-theme"),
            hint: tr!("palette-editor-theme-hint"),
            arg: CmdArg::Options {
                live: None,
                keyed: true,
                list: Rc::new(|| {
                    theme::EditorThemeKind::ALL
                        .into_iter()
                        .map(|k| (k.key().to_string(), k.label().to_string()))
                        .collect()
                }),
                run: {
                    let close = close.clone();
                    Rc::new(move |v: String| {
                        editor_theme.set(theme::EditorThemeKind::from_key(&v));
                        (close)();
                    })
                },
            },
        },
        Command {
            id: "font size",
            label: tr!("palette-font-size"),
            hint: "<8–32>".to_string(),
            arg: CmdArg::Number {
                min: 8,
                max: 32,
                run: {
                    let close = close.clone();
                    Rc::new(move |n: i64| {
                        editor_font.set(n as f32);
                        (close)();
                    })
                },
                empty: None,
            },
        },
        Command {
            id: "increase font size",
            label: tr!("palette-increase-font-size"),
            hint: String::new(),
            arg: instant(
                Rc::new(move || editor_font.update(|f| *f = (*f + 1.0).clamp(8.0, 32.0))),
                &close,
            ),
        },
        Command {
            id: "decrease font size",
            label: tr!("palette-decrease-font-size"),
            hint: String::new(),
            arg: instant(
                Rc::new(move || editor_font.update(|f| *f = (*f - 1.0).clamp(8.0, 32.0))),
                &close,
            ),
        },
        Command {
            id: "indent style",
            label: tr!("palette-indent-style"),
            hint: tr!("palette-indent-style-hint"),
            arg: CmdArg::Options {
                live: None,
                keyed: true,
                list: Rc::new(|| {
                    vec![
                        ("spaces".to_string(), tr!("palette-indent-spaces")),
                        ("tabs".to_string(), tr!("palette-indent-tabs")),
                    ]
                }),
                run: {
                    let close = close.clone();
                    Rc::new(move |v: String| {
                        soft_tabs.set(v == "spaces");
                        (close)();
                    })
                },
            },
        },
        Command {
            id: "indent width",
            label: tr!("palette-indent-width"),
            hint: "<1–8>".to_string(),
            arg: CmdArg::Number {
                min: 1,
                max: 8,
                run: {
                    let close = close.clone();
                    Rc::new(move |n: i64| {
                        tab_width.set(n as usize);
                        (close)();
                    })
                },
                empty: None,
            },
        },
        Command {
            id: "toggle word wrap",
            label: tr!("palette-toggle-word-wrap"),
            hint: String::new(),
            arg: instant(Rc::new(move || word_wrap.update(|w| *w = !*w)), &close),
        },
        Command {
            id: "toggle whitespace",
            label: tr!("palette-toggle-whitespace"),
            hint: tr!("palette-toggle-whitespace-hint"),
            arg: instant(
                Rc::new(move || show_whitespace.update(|w| *w = !*w)),
                &close,
            ),
        },
        Command {
            id: "toggle indent guides",
            label: tr!("palette-toggle-indent-guides"),
            hint: String::new(),
            arg: instant(Rc::new(move || indent_guides.update(|g| *g = !*g)), &close),
        },
        Command {
            id: "switch connection",
            label: tr!("palette-switch-connection"),
            hint: tr!("palette-switch-connection-hint"),
            arg: CmdArg::Options {
                live: None,
                // Connection ids.
                keyed: false,
                list: Rc::new(move || {
                    connections.with(|cs| {
                        cs.iter()
                            .map(|c| (c.id.to_string(), c.name.clone()))
                            .collect()
                    })
                }),
                run: {
                    let close = close.clone();
                    Rc::new(move |v: String| {
                        if let Ok(id) = v.parse::<u64>() {
                            (switch_conn)(id);
                        }
                        (close)();
                    })
                },
            },
        },
        // The SCHEMA gear's entry, from the keyboard — the same door.
        Command {
            id: "server variables",
            label: tr!("palette-server-variables"),
            hint: tr!("palette-server-variables-hint"),
            arg: instant(
                Rc::new({
                    let conn = ui.conn;
                    let overlay = ui.overlay;
                    move || crate::server_vars_view::open_for_active(conn, overlay)
                }),
                &close,
            ),
        },
        // The gear's Performance, on the active tab's database.
        Command {
            id: "performance",
            label: tr!("palette-performance"),
            hint: tr!("palette-performance-hint"),
            arg: instant(
                Rc::new({
                    let conn = ui.conn;
                    let overlay = ui.overlay;
                    let tabs_ui = ui.tabs_ui;
                    move || {
                        let database =
                            focused_database_on(&tabs_ui, conn.active_conn.get_untracked());
                        crate::perf_view::open_for_active(conn, overlay, database)
                    }
                }),
                &close,
            ),
        },
    ];
    // **No "Server Variables" without a connection to read them from**, for
    // the gear's reason: the door would do nothing, and a palette row that
    // closes the palette and does nothing reads as broken.
    let has_conn = {
        let id = active_conn.get_untracked();
        connections.with_untracked(|cs| schemaic_core::connection::by_id(cs, id).is_some())
    };
    if !has_conn {
        cmds.retain(|c| c.id != "server variables" && c.id != "performance");
    }
    // **No "Ask AI" while the assistant is off** — omitted, as the Activity
    // panel is on an engine without sessions. The registry is built per open,
    // so turning the assistant on brings it back at the next.
    if !ai_enabled.get_untracked() {
        cmds.retain(|c| c.id != "ask ai");
    }
    cmds
}

/// Move the active tab by `step` (±1), wrapping around the strip order.
/// Next/Previous Tab, wrapping within the *active connection's* tabs — the only
/// ones the strip is showing, so cycling can't land on an invisible tab.
fn cycle_tab(
    tabs: RwSignal<Vec<crate::Tab>>,
    active: RwSignal<usize>,
    active_conn: RwSignal<u64>,
    step: isize,
) {
    let refs: Vec<(usize, u64)> = tabs.with_untracked(|v| {
        v.iter()
            .map(|t| (t.id, t.conn_id.get_untracked()))
            .collect()
    });
    if let Some(next) = schemaic_core::tabsel::cycle(
        &refs,
        active_conn.get_untracked(),
        Some(active.get_untracked()),
        step,
    ) {
        crate::activate(active, next);
    }
}

/// A non-actionable informational row (Enter does nothing, palette stays open).
///
/// Takes `keys` because a hint is one of the states an argument-command's row
/// passes through while you type — see [`PaletteItem::keys`] on why the keycap
/// has to survive all of them.
fn hint_item(primary: &str, secondary: &str, keys: Option<Cow<'static, str>>) -> PaletteItem {
    PaletteItem {
        keys,
        primary: primary.to_string(),
        secondary: secondary.to_string(),
        // A hint row is inert by nature, but not *disabled*: it stays selectable
        // so Tab can still complete from it, and dimming it would say something
        // about availability that isn't true.
        enabled: true,
        activate: Rc::new(|| {}),
        complete: None,
        match_term: None,
        icon: None,
        right_icon: None,
    }
}

/// What the palette needs to offer snippets: the library, the connection its
/// scopes are judged against, and what activating one does.
///
/// One bundle because they are only meaningful together — the library filtered
/// against a different connection's dialect would silently offer the wrong
/// snippets.
#[derive(Clone)]
struct SnippetSearch {
    items: Memo<Vec<schemaic_core::snippet::Snippet>>,
    dialect: schemaic_core::intel::SqlDialect,
    conn_id: u64,
    insert: Rc<dyn Fn(schemaic_core::snippet::Snippet)>,
}

/// Snippet rows for the palette — the **fifth** category, after names, objects,
/// columns and bodies, and deliberately last: the palette is a way to reach the
/// database, and a saved query is a thing you wrote about it.
///
/// Activating one inserts it at the caret, exactly as clicking its library row
/// does. **It is not recorded in the search history**, and that is the reason
/// snippets can be here at all: a `SearchEntry` resolves against the live
/// catalogue, and a snippet is not a catalogue object — recording one would mean
/// teaching the persisted `ObjectTag` about a thing no schema can confirm.
fn snippet_items(search: &SnippetSearch, q: &str, close: &Rc<dyn Fn()>) -> Vec<PaletteItem> {
    use schemaic_core::snippet;
    search.items.with_untracked(|all| {
        all.iter()
            .filter(|s| snippet::applies(s, search.dialect, search.conn_id))
            .filter(|s| snippet::matches_query(s, q))
            .map(|s| {
                let snip = s.clone();
                let insert = search.insert.clone();
                let close = close.clone();
                PaletteItem {
                    primary: s.name.clone(),
                    // Says what the row *is*, since a snippet's name looks like
                    // nothing else in the list and would otherwise read as a
                    // table nobody can find.
                    secondary: match &s.abbrev {
                        Some(a) if !a.is_empty() => {
                            format!("{} · {a}", tr!("palette-row-snippet"))
                        }
                        _ => tr!("palette-row-snippet"),
                    },
                    enabled: true,
                    activate: Rc::new(move || {
                        (insert)(snip.clone());
                        (close)();
                    }),
                    complete: Some(s.name.clone()),
                    match_term: Some(q.to_string()),
                    icon: Some(ResultIcon::Snippet),
                    right_icon: None,
                    keys: None,
                }
            })
            .collect()
    })
}

/// What the palette's two **text** tiers search — the open tabs and the query
/// history — and how a row of each is opened. Read untracked: the result list
/// follows the query, and tracking every tab's text would re-run the palette
/// on every keystroke in an editor.
#[derive(Clone)]
struct TextSearch {
    tabs: RwSignal<Vec<crate::Tab>>,
    active: RwSignal<usize>,
    history: RwSignal<Vec<schemaic_core::history::HistoryEntry>>,
    open_history: Rc<dyn Fn(schemaic_core::history::HistoryEntry)>,
}

/// Open-tab rows — the **sixth** category: this connection's tabs whose text
/// holds the term (`body_search::TextScan`, the body tier's rule over text that
/// is not indexed, so bounded by `TAB_SCAN_BUDGET`), one row per tab at its
/// first match. Activating one switches to the tab and puts the caret on the
/// match (`Tab::jump_offset`). A tab on a hidden database is left out, as its
/// database's objects are. Not recorded in the search history: a tab is no
/// catalogue object.
fn tab_items(
    search: &TextSearch,
    needle: &str,
    conn: u64,
    hidden: &HashSet<String>,
    close: &Rc<dyn Fn()>,
) -> Vec<PaletteItem> {
    use schemaic_core::body_search::{TAB_HIT_CAP, TAB_SCAN_BUDGET, TextScan};
    let tabs: Vec<crate::Tab> = search.tabs.with_untracked(|tabs| {
        tabs.iter()
            .filter(|t| t.conn_id.get_untracked() == conn)
            .filter(|t| {
                t.database.with_untracked(|db| {
                    db.as_deref()
                        .is_none_or(|d| schemaic_core::schema::db_visible(hidden, d))
                })
            })
            .copied()
            .collect()
    });
    let mut scan = TextScan::new(needle, TAB_HIT_CAP, TAB_SCAN_BUDGET);
    for (i, tab) in tabs.iter().enumerate() {
        if scan.done() {
            break;
        }
        // Borrowed, never cloned: a tab may hold megabytes.
        tab.query.with_untracked(|text| scan.offer(i, text));
    }
    scan.finish()
        .into_iter()
        .map(|hit| {
            let tab = tabs[hit.index];
            let (active, tabs_sig, close) = (search.active, search.tabs, close.clone());
            PaletteItem {
                primary: tab.title(),
                secondary: format!("{} · {}", tr!("palette-row-open-tab"), hit.snippet),
                enabled: true,
                activate: Rc::new(move || {
                    // The tab may have closed since the row was built.
                    if tabs_sig.with_untracked(|ts| ts.iter().any(|t| t.id == tab.id)) {
                        crate::activate(active, tab.id);
                        tab.jump_offset.set(Some(hit.at));
                    }
                    (close)();
                }),
                complete: None,
                // Nothing highlighted: the primary line is the tab's title,
                // which is not what matched — the body tier's rule.
                match_term: None,
                icon: Some(ResultIcon::OpenTab),
                right_icon: None,
                keys: None,
            }
        })
        .collect()
}

/// History rows — the **seventh** and last category: this connection's past
/// statements that match the term (`history::palette_hits`, the panel's own
/// filter, newest first), skipping those run against a hidden database.
/// Activating one opens it in a new tab, exactly as the history panel's row
/// does — **without running it**, so nothing here goes near the write guard.
/// Not recorded in the search history.
fn history_items(
    search: &TextSearch,
    needle: &str,
    conn: u64,
    hidden: &HashSet<String>,
    close: &Rc<dyn Fn()>,
) -> Vec<PaletteItem> {
    use schemaic_core::history;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    search.history.with_untracked(|entries| {
        history::palette_hits(
            entries,
            conn,
            |d| schemaic_core::schema::db_visible(hidden, d),
            needle,
            history::PALETTE_HISTORY_CAP,
        )
        .into_iter()
        .map(|i| {
            let entry = entries[i].clone();
            // The matching line where the fold finds one; the statement's
            // start where the match is the panel's (across a line break, or
            // on the database or tab name).
            let line = schemaic_core::body_search::body_snippet(&entry.sql, needle)
                .unwrap_or_else(|| history::preview(&entry.sql).chars().take(60).collect());
            let mut secondary = format!(
                "{} · {}",
                tr!("palette-row-history"),
                crate::i18n::relative_time(entry.ts, now)
            );
            if let Some(db) = &entry.database {
                secondary.push_str(" · ");
                secondary.push_str(db);
            }
            let (open, close) = (search.open_history.clone(), close.clone());
            PaletteItem {
                primary: line,
                secondary,
                enabled: true,
                activate: Rc::new(move || {
                    (open)(entry.clone());
                    (close)();
                }),
                complete: None,
                match_term: Some(needle.to_string()),
                icon: Some(ResultIcon::History),
                right_icon: None,
                keys: None,
            }
        })
        .collect()
    })
}

/// The open-tab rows then the history rows, for the active connection.
fn text_tiers(
    texts: &TextSearch,
    needle: &str,
    active_conn: RwSignal<u64>,
    hidden: Memo<HashSet<String>>,
    close: &Rc<dyn Fn()>,
) -> Vec<PaletteItem> {
    let needle = needle.trim();
    let conn = active_conn.get_untracked();
    hidden.with_untracked(|hidden| {
        let mut rows = tab_items(texts, needle, conn, hidden, close);
        rows.extend(history_items(texts, needle, conn, hidden, close));
        rows
    })
}

/// Turn a parsed query into the list of rows to show. `caret_end` is pulsed by a
/// command→argument transition so the caret jumps to the end of the inserted text.
#[allow(clippy::too_many_arguments)]
fn build_items(
    parsed: schemaic_core::palette::Parsed,
    commands: &[Command],
    db_nodes: RwSignal<Vec<ConnNode>>,
    hidden: Memo<HashSet<String>>,
    active_conn: RwSignal<u64>,
    search_history: RwSignal<Vec<schemaic_core::search_history::SearchEntry>>,
    open_table: &Rc<dyn Fn(TableSource)>,
    open_table_col: &Rc<dyn Fn(TableSource, String)>,
    open_object: &Rc<dyn Fn(String, schemaic_core::schema::ObjectItem)>,
    close: &Rc<dyn Fn()>,
    query: RwSignal<String>,
    caret_end: RwSignal<u64>,
    snippets: &SnippetSearch,
    texts: &TextSearch,
) -> Vec<PaletteItem> {
    use schemaic_core::palette::Parsed;
    match parsed {
        // Default table/column search: a table hit opens the table; a column hit
        // opens the table AND selects + scrolls to that column (same as a schema-tree
        // column double-click). Each row carries a schema-style icon. With an EMPTY
        // query we instead show this connection's recent activations (search history),
        // each marked with a trailing rotate-ccw-clock — they vanish once you type.
        Parsed::Search(q) => {
            let needles = FindNeedles::of(&q);
            let q = needles.name.clone();
            if q.is_empty() {
                let conn = active_conn.get_untracked();
                // `recent_visible`, not `recent`: a hidden database is gone
                // from Find-Anywhere on *both* branches. The typed branch a
                // few lines down filters through `db_visible` inside
                // `find_matches`; this one used to ask only about `conn_id`,
                // so hiding a database left its history rows offered until you
                // typed a character.
                let recent = hidden.with_untracked(|hidden| {
                    search_history.with_untracked(|v| {
                        schemaic_core::search_history::recent_visible(v, conn, hidden)
                    })
                });
                return recent
                    .into_iter()
                    .filter_map(|e| {
                        // An object entry resolves against the live schema; one
                        // whose type has since been dropped (or whose kind this
                        // build doesn't know) is dropped from the list rather
                        // than offered as a row that opens nothing.
                        if let Some(tag) = e.object {
                            let item = lookup_object(
                                db_nodes,
                                &e.database,
                                e.schema.as_deref(),
                                tag.kind()?,
                                &e.table,
                            )?;
                            return Some(object_result_item(
                                e.database,
                                item,
                                true, // history row → trailing clock marker
                                None, // nothing to highlight (empty query)
                                active_conn,
                                search_history,
                                open_object.clone(),
                                close.clone(),
                            ));
                        }
                        let source = TableSource::new(e.database, e.schema, e.table);
                        let left = lookup_result_icon(db_nodes, &source, e.column.as_deref());
                        Some(search_result_item(
                            source,
                            e.column,
                            left,
                            true,
                            None,
                            active_conn,
                            search_history,
                            open_table.clone(),
                            open_table_col.clone(),
                            close.clone(),
                        ))
                    })
                    .collect();
            }
            let (hits, bodies) = find_matches(
                db_nodes,
                hidden,
                &needles,
                80,
                schemaic_core::body_search::BODY_HIT_CAP,
            );
            let bodies = bodies.into_iter().map(|b| {
                body_result_item(
                    b,
                    active_conn,
                    search_history,
                    open_table.clone(),
                    open_table_col.clone(),
                    open_object.clone(),
                    close.clone(),
                )
            });
            hits.into_iter()
                .map(|hit| match hit.target {
                    FindTarget::Table { source, column } => search_result_item(
                        source,
                        column,
                        Some(hit.icon),
                        false,
                        Some(q.clone()),
                        active_conn,
                        search_history,
                        open_table.clone(),
                        open_table_col.clone(),
                        close.clone(),
                    ),
                    FindTarget::Object { database, item } => object_result_item(
                        database,
                        item,
                        false,
                        Some(q.clone()),
                        active_conn,
                        search_history,
                        open_object.clone(),
                        close.clone(),
                    ),
                })
                .chain(bodies)
                .chain(snippet_items(snippets, &q, close))
                .chain(text_tiers(texts, &needles.body, active_conn, hidden, close))
                .collect()
        }
        // Command mode, still choosing: filter the command list. Instant commands
        // run on Enter; argument-commands transition into argument entry.
        Parsed::Filter(f) => {
            let f = f.trim().to_lowercase();
            commands
                .iter()
                // The English name filters too, so an English word finds its
                // command in any language (`Command::id`).
                .filter(|c| f.is_empty() || c.name().contains(&f) || c.id.contains(&f))
                .map(|c| {
                    // Tab/ghost target: the **label**, as shown on the row, plus a
                    // trailing space for argument-commands so the caret lands ready
                    // for the argument. Completing `c.name` instead put a string in
                    // the box that the row never showed. The parser lowercases
                    // before matching, so the typed label resolves to `c.name`
                    // regardless of case, and `ghost_suffix` already compares
                    // case-insensitively against an original-cased target.
                    let complete = if c.takes_arg() {
                        format!(">{} ", c.label)
                    } else {
                        format!(">{}", c.label)
                    };
                    let activate: Rc<dyn Fn()> = match &c.arg {
                        CmdArg::Instant(run) => run.clone(),
                        // Argument-command: transition into argument entry (same as
                        // accepting the completion) and move the caret to the end.
                        _ => {
                            // Reuses `complete`, so Enter types exactly what Tab
                            // would; the two can't drift apart.
                            let s = complete.clone();
                            Rc::new(move || {
                                query.set(s.clone());
                                caret_end.update(|n| *n += 1);
                            })
                        }
                    };
                    PaletteItem {
                        primary: c.label.clone(),
                        secondary: c.hint.clone(),
                        enabled: true,
                        activate,
                        complete: Some(complete),
                        match_term: Some(f.clone()),
                        icon: None,
                        right_icon: None,
                        // The command list is the one place a keycap earns its
                        // room: this is what people open when they can't
                        // remember the key.
                        keys: crate::shortcuts::command_keys(c.id),
                    }
                })
                .collect()
        }
        // A resolved argument-command: render its argument choices/results.
        Parsed::Command { name, arg } => {
            let Some(c) = commands.iter().find(|c| c.is_named(&name)) else {
                return Vec::new();
            };
            match &c.arg {
                CmdArg::Instant(run) => vec![PaletteItem {
                    primary: c.label.clone(),
                    secondary: String::new(),
                    enabled: true,
                    activate: run.clone(),
                    complete: None,
                    match_term: None,
                    icon: None,
                    right_icon: None,
                    keys: crate::shortcuts::command_keys(c.id),
                }],
                CmdArg::Options {
                    list,
                    run,
                    live,
                    keyed,
                } => {
                    let a = arg.trim().to_lowercase();
                    list()
                        .into_iter()
                        .filter(|(v, l)| option_kept(v, l, &a, *keyed))
                        .map(|(v, l)| {
                            let run = run.clone();
                            let v2 = v.clone();
                            PaletteItem {
                                primary: l.clone(),
                                secondary: String::new(),
                                // Most option lists have nothing that can go
                                // temporarily unavailable, so `live` is `None` and
                                // every row stands.
                                enabled: live.as_ref().is_none_or(|f| f(&v)),
                                activate: Rc::new(move || (run)(v2.clone())),
                                // Tab fills the argument with the option as *shown*,
                                // not the value behind it — that value is a config
                                // key or a row id, so Switch Connection completed a
                                // connection's name to a bare number and Editor
                                // Theme turned "One Dark Pro" into "one-dark-pro".
                                // Running still goes through this row's own
                                // `activate`, which holds the value, so nothing
                                // depends on the typed text round-tripping.
                                complete: Some(format!(">{} {}", c.label, l)),
                                match_term: Some(a.clone()),
                                icon: None,
                                right_icon: None,
                                keys: None,
                            }
                        })
                        .collect()
                }
                CmdArg::Number {
                    min,
                    max,
                    run,
                    empty,
                } => {
                    // The keycap rides every state of this row. Tab-completing
                    // `>go` to `>Go to Line ` moves the row from the command list
                    // into this branch, and dropping it here made the binding
                    // blink out of existence on the keystroke that *selected* the
                    // command — which is exactly when it was being read.
                    let keys = crate::shortcuts::command_keys(c.id);
                    let t = arg.trim();
                    if t.is_empty() {
                        return match empty {
                            Some(e) => vec![PaletteItem {
                                primary: c.label.clone(),
                                secondary: "↵".to_string(),
                                enabled: true,
                                activate: e.clone(),
                                complete: None,
                                match_term: None,
                                icon: None,
                                right_icon: None,
                                keys,
                            }],
                            None => vec![hint_item(&c.label, &c.hint, keys)],
                        };
                    }
                    match t.parse::<i64>() {
                        Ok(n) => {
                            let clamped = n.clamp(*min, *max);
                            let run = run.clone();
                            vec![PaletteItem {
                                primary: c.label.clone(),
                                secondary: format!("→ {clamped}"),
                                enabled: true,
                                activate: Rc::new(move || (run)(clamped)),
                                complete: None,
                                match_term: None,
                                icon: None,
                                right_icon: None,
                                keys,
                            }]
                        }
                        Err(_) => vec![hint_item(&c.label, &tr!("palette-enter-number"), keys)],
                    }
                }
                CmdArg::Text(f) => f(&arg),
            }
        }
    }
}

// Find Anywhere / command palette. No `>` prefix → table/column search; a `>`
// prefix enters command mode (see `schemaic_core::palette` + `palette_commands`).
/// The dim tail of `complete` beyond what the user has typed — the inline ghost
/// showing where Tab would land — or `None` when there is nothing to show.
///
/// [`schemaic_core::text::completion_tail`] is the rule, char boundaries and
/// all; it is shared with [`crate::FieldCfg::suggest`]'s ghost, which is the
/// same picture in a form field. The one thing the palette adds is the empty
/// query: its box shows the selected row's whole name before anything is typed,
/// which a form field deliberately does not.
fn ghost_suffix(complete: &str, query: &str) -> Option<String> {
    if query.is_empty() {
        return (!complete.is_empty()).then(|| complete.to_string());
    }
    schemaic_core::text::completion_tail(complete, query).map(str::to_string)
}

pub(crate) fn find_overlay(ui: Ui) -> impl IntoView {
    let open = ui.overlay.find_open;
    let query = ui.overlay.find_query;
    let db_nodes = ui.schema.db_nodes;
    let hidden = ui.schema.hidden_dbs;
    let open_table = ui.tab_actions.open_table.clone();
    let open_table_col = ui.tab_actions.open_table_col.clone();
    let active_conn = ui.conn.active_conn;
    let search_history = ui.overlay.search_history;
    let ui_reg = ui.clone(); // for building the command registry per open
    // Snippets are the palette's fifth category. The dialect comes from the
    // active connection, like the library panel's, so the scopes are judged
    // against the connection whose objects the rest of the list is about.
    let snippet_items_sig = ui.snippets.items;
    let insert_snippet = ui.snippet_actions.insert.clone();
    // The open tabs and the query history — the last two categories.
    let text_search = TextSearch {
        tabs: ui.tabs_ui.tabs,
        active: ui.tabs_ui.active,
        history: ui.history.entries,
        open_history: ui.history_actions.open.clone(),
    };
    let connections_for_dialect = ui.conn.connections;
    let snippet_dialect = floem::reactive::create_memo(move |_| {
        let cid = active_conn.get();
        connections_for_dialect
            .with(|cs| {
                cs.iter()
                    .find(|c| c.id == cid)
                    .map(|c| schemaic_core::intel::SqlDialect::from_db_type(&c.db_type))
            })
            .unwrap_or_default()
    });
    // Activating a type / domain / sequence opens the object editor — the same
    // action its schema-tree row takes. Built here rather than on an actions
    // bundle because the editor lives in this crate; the palette needs no help
    // from the app to reach it.
    let open_object: Rc<dyn Fn(String, schemaic_core::schema::ObjectItem)> = {
        let (conn, tree, ddl) = (ui.conn, ui.schema, ui.ddl);
        let actions = ui.schema_actions.clone();
        Rc::new(move |database, item| {
            crate::object_editor::open_for_object(conn, tree, ddl, &actions, &database, &item);
        })
    };

    dyn_container(
        move || open.get(),
        move |is_open| {
            if !is_open {
                return empty().into_any();
            }
            let open_table = open_table.clone();
            let ui_reg = ui_reg.clone();
            let insert_snippet = insert_snippet.clone();
            // Custom box (not `text_input`) so we control Escape → close. Closing
            // also clears the query, so reopening Find starts blank and a stale
            // result list never flashes.
            let close: Rc<dyn Fn()> = Rc::new(move || {
                query.set(String::new());
                open.set(false);
            });

            // The command registry (rebuilt per open) + the names of its
            // argument-taking commands, which the pure parser needs.
            let commands = Rc::new(palette_commands(&ui_reg, close.clone()));
            assert_names_match_labels(&commands);
            // Both names of each — its label's and its English one.
            let arg_names: Vec<String> = commands
                .iter()
                .filter(|c| c.takes_arg())
                .flat_map(Command::names)
                .collect();

            // Current rows + the keyboard-selected index, recomputed from the query.
            let items: RwSignal<Vec<PaletteItem>> = RwSignal::new(Vec::new());
            let selected = RwSignal::new(0usize);
            // Pulsed to move the caret to the end after a completion/transition.
            let caret_end = RwSignal::new(0u64);
            // Programmatic scroll target for keyboard nav (grid pattern: the scroll
            // reads this, its own on_scroll is owned by `autohide`).
            let list_scroll: RwSignal<Option<floem::kurbo::Point>> = RwSignal::new(None);
            {
                let commands = commands.clone();
                let open_table = open_table.clone();
                let open_table_col = open_table_col.clone();
                let open_object = open_object.clone();
                let close = close.clone();
                let text_search = text_search.clone();
                create_effect(move |prev: Option<String>| {
                    let raw = query.get();
                    // Everything the results are built from, tracked. `build_items`
                    // reads all of this *untracked* underneath, so the effect used
                    // to re-run on a keystroke and nothing else: searching while the
                    // per-database schemas were still landing (they arrive one
                    // signal at a time, seconds apart) said "Nothing found" and
                    // stayed there until the user typed another character. It costs
                    // nothing per keystroke — it adds exactly the missing re-run.
                    db_nodes.with(|nodes| nodes.iter().for_each(|n| n.schema.track()));
                    hidden.track();
                    active_conn.track();
                    let names: Vec<&str> = arg_names.iter().map(String::as_str).collect();
                    let parsed = schemaic_core::palette::parse(&raw, &names);
                    items.set(build_items(
                        parsed,
                        &commands,
                        db_nodes,
                        hidden,
                        active_conn,
                        search_history,
                        &open_table,
                        &open_table_col,
                        &open_object,
                        &close,
                        query,
                        caret_end,
                        &SnippetSearch {
                            items: snippet_items_sig,
                            dialect: snippet_dialect.get_untracked(),
                            conn_id: active_conn.get_untracked(),
                            insert: insert_snippet.clone(),
                        },
                        &text_search,
                    ));
                    // Reset the cursor to the top for a new *query* only — a schema
                    // landing now re-runs this too, and it must not yank the
                    // selection out from under someone mid-arrow-key.
                    //
                    // The *first live* row, not row 0: a query whose best match is
                    // a panel the window is currently too narrow for would
                    // otherwise open with the cursor parked on a row Enter refuses.
                    if prev.as_deref() != Some(raw.as_str()) {
                        let live = items
                            .with_untracked(|v| v.iter().map(|it| it.enabled).collect::<Vec<_>>());
                        selected.set(first_enabled(&live));
                    }
                    raw
                });
            }

            // Activate the selected row (Enter or click). A disabled row has no
            // action — the arrows never land on one, but the list is rebuilt on
            // every keystroke and the window can narrow while the palette is open,
            // so the cursor can be sitting on a row that has just gone dead.
            let open_sel: Rc<dyn Fn()> = Rc::new(move || {
                let act = items.with_untracked(|v| {
                    v.get(selected.get_untracked())
                        .filter(|it| it.enabled)
                        .map(|it| it.activate.clone())
                });
                if let Some(act) = act {
                    (act)();
                }
            });
            // Tab accepts the selected row's completion (the ghost): set the query
            // to it and move the caret to the end.
            let on_tab: Rc<dyn Fn()> = Rc::new(move || {
                let comp = items.with_untracked(|v| {
                    v.get(selected.get_untracked())
                        .and_then(|it| it.complete.clone())
                });
                if let Some(c) = comp {
                    query.set(c);
                    caret_end.update(|n| *n += 1);
                }
            });
            // The arrows walk live rows only, so a dimmed one is not somewhere the
            // keyboard can stop. Clamped, not wrapped — see `list_step_enabled`.
            let step = move |down: bool| {
                let live =
                    items.with_untracked(|v| v.iter().map(|it| it.enabled).collect::<Vec<_>>());
                if let Some(next) = list_step_enabled(&live, selected.get_untracked(), down) {
                    selected.set(next);
                }
            };
            let on_up: Rc<dyn Fn()> = Rc::new(move || step(false));
            let on_down: Rc<dyn Fn()> = Rc::new(move || step(true));

            let field = search_box(
                query,
                close.clone(),
                on_up,
                on_down,
                open_sel.clone(),
                on_tab,
                caret_end,
            );
            // Ghost completion: the dim tail of the selected row's `complete` beyond
            // what's typed, painted over the input right after the text — so Tab's
            // target is visible inline. Only when the typed text is a prefix of it.
            let ghost = dyn_container(
                move || {
                    let q = query.get();
                    let sel = selected.get();
                    items.with(|v| {
                        v.get(sel)
                            .and_then(|it| it.complete.clone())
                            .and_then(|c| ghost_suffix(&c, &q))
                    })
                },
                move |g| match g {
                    Some(suffix) => text(suffix)
                        // Match the field's 1.46 line-height factor so the ghost
                        // glyph sits on the same baseline as the typed text (a
                        // default, tighter line box floated it ~4px too high). The
                        // placeholder colour keeps it a subtle hint, not competing
                        // with the typed text.
                        //
                        // Ends in a `…` at the field's inner edge: a completion
                        // can be a whole statement (Go to Statement), and an
                        // unbounded ghost ran past the field and the palette.
                        .style(|s| {
                            s.color(theme::placeholder())
                                .font_size(theme::scaled_font(16.0))
                                .line_height(1.46)
                                .min_width(0.0)
                                .max_width_full()
                                .text_ellipsis()
                        })
                        .into_any(),
                    None => empty().into_any(),
                },
            )
            .style(move |s| {
                // Right after the typed text: box border (1) + horizontal padding +
                // the measured width of the query **at the size the field draws
                // it**. `search_box` passes `|| theme::scaled_font(16.0)`, so a
                // literal 16 here measured half the rendered width at 200% and
                // laid the ghost suffix on top of the query instead of after it.
                let x =
                    1.0 + chat_pad_h() + measure_text_px_at(&query.get(), crate::palette_font());
                s.absolute()
                    .inset_left(x)
                    .inset_right(1.0 + chat_pad_h())
                    .inset_top(1.0 + chat_pad_v())
            })
            .pointer_events(|| false);
            let input = stack((field, ghost)).style(|s| s.width_full());

            // Suggestions: live search results while typing, or this connection's
            // recent history when the query is empty. Empty query AND no history →
            // just the box; a typed query with no matches → "Nothing found".
            let results = dyn_container(
                move || items.get(),
                move |list| {
                    if list.is_empty() {
                        if query.with_untracked(|q| q.is_empty()) {
                            return empty().into_any(); // nothing typed, no history
                        }
                        // Left-aligned like a normal result row (same padding), 13px.
                        return text(tr!("palette-nothing-found"))
                            .style(|s| {
                                s.color(theme::text_muted())
                                    .font_size(theme::scaled_font(14.0))
                                    .padding_horiz(theme::scaled(12.0))
                                    .padding_vert(theme::scaled(9.0))
                            })
                            .into_any();
                    }
                    // Same look as the dropdown menus (menu_item_style): the primary
                    // label then a dim secondary, left-aligned. The keyboard-selected
                    // row is highlighted; click or Enter activates it.
                    let total = list.len();
                    v_stack_from_iter(list.into_iter().enumerate().map(move |(i, item)| {
                        let activate = item.activate.clone();
                        // Every cell picks its own colour, and floem 0.2 has no
                        // opacity property, so a row that can't be activated is
                        // faded one cell at a time — see `ROW_DEAD_ALPHA`.
                        let live = item.enabled;
                        let fade = move |c: floem::peniko::Color| {
                            if live {
                                c
                            } else {
                                c.multiply_alpha(ROW_DEAD_ALPHA)
                            }
                        };
                        // Schema-style leading icon for table/column hits (commands
                        // carry none). Text keeps its normal colour.
                        let mut cells: Vec<AnyView> = Vec::new();
                        if let Some(ic) = item.icon {
                            cells.push(
                                icons::icon(ic.glyph(), 16.0)
                                    .style(move |s| s.color(fade(ic.color())).flex_shrink(0.0_f32))
                                    .into_any(),
                            );
                        }
                        cells.push(
                            highlighted_primary(&item.primary, &item.match_term, live).into_any(),
                        );
                        // Ellipsized like the primary: a long secondary — Toggle
                        // panel's list of panels — ran off the row's right edge.
                        // It gives way first: at equal shrink the two shared the
                        // cut and the command's own name lost half of itself.
                        cells.push(
                            crate::widgets::ellipsized_text(item.secondary.clone(), move |s| {
                                s.color(fade(theme::text_muted()))
                                    .font_size(theme::scaled_font(14.0))
                            })
                            .style(|s| s.flex_shrink(1000.0_f32))
                            .into_any(),
                        );
                        // Trailing keycap and history marker, pushed to the far
                        // right by a single spacer — two spacers would split the
                        // free space between them and strand the keycap mid-row.
                        if item.keys.is_some() || item.right_icon.is_some() {
                            cells.push(empty().style(|s| s.flex_grow(1.0_f32)).into_any());
                        }
                        if let Some(keys) = item.keys.as_deref() {
                            // The one keycap, which the context menus draw too.
                            cells.push(crate::widgets::keycap(keys.to_string(), fade).into_any());
                        }
                        if let Some(ri) = item.right_icon {
                            cells.push(
                                icons::icon(ri, 15.0)
                                    .style(move |s| {
                                        s.color(fade(theme::text_faint())).flex_shrink(0.0_f32)
                                    })
                                    .into_any(),
                            );
                        }
                        let row = h_stack_from_iter(cells)
                            .on_click_stop(move |_| {
                                // A dead row swallows the click rather than
                                // ignoring it: `on_click_stop` keeps the press off
                                // the backdrop below, so the palette does not close
                                // under a click the user meant for a row.
                                if live {
                                    selected.set(i);
                                    (activate)();
                                }
                            })
                            .style(move |s| {
                                // +3px over menu_item_style's 6px vertical padding.
                                let s = menu_item_style(s).padding_vert(theme::scaled(9.0));
                                // No highlight on a dead row even if the cursor is
                                // parked there: the list can rebuild under it (the
                                // window narrows while the palette is open), and a
                                // selected-looking row that Enter refuses is the
                                // thing this whole change is about.
                                if selected.get() == i && live {
                                    s.background(theme::row_selected())
                                } else {
                                    s
                                }
                            });
                        // Keep the keyboard-selected row in view. The ends scroll fully to
                        // the top / bottom (so the first row clears the input's 10px gap
                        // and the last row reaches the end); middle rows reveal minimally
                        // (deferred a tick so it clamps against settled layout).
                        let row_id = row.id();
                        create_effect(move |_| {
                            if selected.get() != i {
                                return;
                            }
                            if i == 0 {
                                list_scroll.set(Some(floem::kurbo::Point::ZERO));
                            } else if i + 1 == total {
                                list_scroll.set(Some(floem::kurbo::Point::new(0.0, 1.0e7)));
                            } else {
                                list_scroll.set(None);
                                floem::action::exec_after(std::time::Duration::ZERO, move |_| {
                                    row_id.scroll_to(None);
                                });
                            }
                        });
                        row
                    }))
                    // Right gutter clears the floating scrollbar (3px edge inset +
                    // 6px handle) so a row's highlight stops just before it rather
                    // than running underneath.
                    .style(|s| s.flex_col().width_full().padding_right(theme::scaled(10.0)))
                    .into_any()
                },
            )
            // Fill the scroll's viewport width so the inner v_stack's `width_full`
            // (and each row's highlight) spans edge to edge, not just content width.
            .style(|s| s.width_full());

            // Panel: 550px input + 15px padding all around (→ 580px wide), results
            // below. Sizes to content; the results scroll caps its height. (Widened
            // from 430 so long `table.column` rows + the history clock don't clip.)
            let panel = v_stack((
                input,
                autohide(scroll(results).scroll_to(move || list_scroll.get()))
                    // 10px gap here (not inside the content) so the scrollbar clears
                    // the input too, and the first row keeps the gap when scrolled up.
                    // Only when there's something to show (search results or history) —
                    // an empty list collapses the container, so the panel's padding
                    // stays even around the bare box.
                    .style(move |s| {
                        let s = s.width_full().max_height(modal_body_h(360.0));
                        if items.with(|l| l.is_empty()) {
                            s
                        } else {
                            s.margin_top(theme::scaled(10.0))
                        }
                    }),
            ))
            .on_click_stop(|_| {})
            .style(|s| {
                panel_style(s)
                    .width(modal_w(580.0))
                    .padding(theme::scaled(15.0))
                    // 80px from the top of the *window*, which is not the top of
                    // this margin's container: the modal layer every backdrop
                    // hangs in starts `HEADER_H` down, so the bar's height comes
                    // off the figure. Written as the subtraction rather than as
                    // the answer, because 40 next to a 40px-tall title bar reads
                    // like a coincidence.
                    .margin_top(find_top() - theme::header_h())
                    .border_color(theme::modal_border())
            });

            // Top-anchored (command-palette style), #000 @ 50% backdrop, click-away closes.
            let close_esc = close.clone();
            container(panel)
                .on_key_down(
                    Key::Named(NamedKey::Escape),
                    |_| true,
                    move |_| (close_esc)(),
                )
                .on_click_stop(move |_| (close)())
                .style(|s| {
                    s.size_full()
                        .flex_col()
                        .items_center()
                        .justify_start()
                        .background(theme::modal_backdrop())
                })
                .into_any()
        },
    )
    .style(move |s| {
        if open.get() {
            s.absolute().inset(0.0)
        } else {
            s
        }
    })
}

/// "You have an open transaction" — the question raised by anything that would
/// strand one (leaving Manual mode, closing the tab, switching its database).
///
/// Deliberately *not* dismissed by clicking away: there's no safe default
/// between committing and discarding someone's uncommitted writes. Cancel is
/// spelled out as a button, and it abandons the action that raised the prompt
/// rather than the transaction — which is why **Escape answers Cancel** too:
/// every modal closes on Escape (issue #15), and here closing is the answer
/// that commits nothing and discards nothing.
pub(crate) fn tx_prompt_overlay(o: OverlayUi) -> impl IntoView {
    let prompt = o.tx_prompt;

    dyn_container(
        move || prompt.get(),
        move |p| {
            let Some(p) = p else {
                return empty().into_any();
            };
            // Whole sentences with the count's plural inside, so a language can
            // put the tab's name and the count where its grammar wants them.
            let body = if p.can_commit {
                tr!("tx-prompt-body", tab = p.tab.clone(), n = p.stmts)
            } else {
                // Postgres aborted it, so committing isn't on the table.
                tr!("tx-prompt-body-aborted", tab = p.tab.clone(), n = p.stmts)
            };

            // One button row: Cancel (quiet) · Rollback (danger) · Commit — all
            // three in a ring of their own, left to right. This modal asks about
            // **uncommitted writes** and its three buttons were once outside
            // every ring, so the keyboard could do nothing about a question the
            // app itself had raised. Escape answers Cancel (see the doc above).
            //
            // **The standard modal** (GitHub #25), as `confirm_overlay` is: the
            // titled bar, a padded body, the footer of filled actions. Cancel is
            // `Neutral`, Rollback `Danger` — it discards writes — and Commit
            // `Primary`. The ✕ answers Cancel, as Escape does, and is last in
            // the ring (`TITLE_CLOSE_TAB`), so the first Tab still lands on
            // Cancel.
            let ring = crate::widgets::FocusRing::new();
            let resolve = p.resolve.clone();
            let cancel = {
                let r = resolve.clone();
                action_button(
                    tr!("dialog-cancel"),
                    ActionKind::Neutral,
                    true,
                    ring.clone(),
                    ACTION_TAB,
                    move || (r)(TxChoice::Cancel),
                )
            };
            let rollback = {
                let r = resolve.clone();
                // "Rollback", matching the status bar's action and the body text.
                action_button(
                    tr!("tx-prompt-rollback"),
                    ActionKind::Danger,
                    true,
                    ring.clone(),
                    ACTION_TAB + 10,
                    move || (r)(TxChoice::Rollback),
                )
            };
            // Built only when it applies, never built-and-hidden: `hide()` is
            // `display: none`, so the view is still in the tree and still in the
            // ring, and Tab would land on a button nobody can see — offering to
            // commit a transaction PostgreSQL has already aborted.
            let commit: AnyView = if p.can_commit {
                let r = resolve.clone();
                action_button(
                    tr!("tx-prompt-commit"),
                    ActionKind::Primary,
                    true,
                    ring.clone(),
                    ACTION_TAB + 20,
                    move || (r)(TxChoice::Commit),
                )
                .into_any()
            } else {
                crate::widgets::nothing()
            };
            let close: Rc<dyn Fn()> = {
                let r = resolve.clone();
                Rc::new(move || (r)(TxChoice::Cancel))
            };

            let panel = v_stack((
                modal_title_owned(tr!("tx-prompt-title"), close, ring.clone()),
                text(body).style(|s| {
                    s.width_full()
                        .color(theme::text())
                        .font_size(theme::font_body())
                        .line_height(1.4)
                        .padding_horiz(modal_pad_h())
                        .padding_vert(theme::scaled(18.0))
                }),
                modal_footer(
                    h_stack((cancel, rollback, commit))
                        .style(|s| s.flex_row().items_center().gap(action_gap())),
                ),
            ))
            .on_click_stop(|_| {})
            .style(|s| panel_style(s).width(modal_w(470.0)));

            // Take focus so the editor and the global shortcuts behind the
            // backdrop stop receiving keys — Ctrl+W closing another tab while
            // this one is asking about a transaction would be a mess. Escape is
            // Cancel: it abandons the action that raised the prompt and leaves
            // the transaction exactly as it was. It used to be swallowed, the
            // one modal Escape did not close (issue #15).
            //
            // The ring is what lets Tab reach the three answers. There is
            // deliberately **no backdrop dismiss** — clicking away from a
            // question about uncommitted writes is not an answer.
            let esc = resolve.clone();
            crate::widgets::focus_root_with_ring(container(panel), ring)
                .on_key_down(
                    Key::Named(NamedKey::Escape),
                    |_| true,
                    move |_| (esc)(TxChoice::Cancel),
                )
                .style(|s| {
                    s.size_full()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .background(theme::modal_backdrop())
                })
                .into_any()
        },
    )
    .style(move |s| {
        if prompt.get().is_some() {
            s.absolute().inset(0.0)
        } else {
            s
        }
    })
}

/// The shared yes/no confirmation — "are you sure?" for anything destructive.
/// Same chrome as `tx_prompt_overlay`, but with a safe default: Escape and
/// clicking the backdrop both answer No, because declining a confirm never
/// loses anything. (The transaction prompt answers Escape with Cancel, but
/// keeps no backdrop dismiss.)
///
/// Generic by design — raise it through [`crate::Confirm`] rather than writing
/// another one-off modal.
pub(crate) fn confirm_overlay(confirm: RwSignal<Option<Confirm>>) -> impl IntoView {
    dyn_container(
        move || confirm.get(),
        move |c| {
            let Some(c) = c else {
                return empty().into_any();
            };
            // Answer once and close. Shared by both buttons, Escape, and the
            // backdrop, so no path can leave the modal up or resolve twice.
            let answer: Rc<dyn Fn(bool)> = {
                let resolve = c.resolve.clone();
                Rc::new(move |yes: bool| {
                    confirm.set(None);
                    (resolve)(yes);
                })
            };

            // **The standard modal** (GitHub #25): the titled bar with its ✕, a
            // padded body, and the bordered footer of filled actions every other
            // dialog has. It was a bare panel with a bold line for a title and
            // two coloured *text* buttons, which nothing else in the app wore.
            //
            // No before Yes, left to right as they sit — so the *first* Tab
            // lands on declining, which is always the safe side of a confirm.
            // The ✕ is `TITLE_CLOSE_TAB`, last in the ring, and answers No.
            // Yes is `Danger`: this is the question raised before a destructive
            // action, which is why its text was red before it was a fill.
            let ring = crate::widgets::FocusRing::new();
            let no = {
                let a = answer.clone();
                action_button(
                    tr!("dialog-no"),
                    ActionKind::Neutral,
                    true,
                    ring.clone(),
                    ACTION_TAB,
                    move || (a)(false),
                )
            };
            let yes = {
                let a = answer.clone();
                action_button(
                    tr!("dialog-yes"),
                    ActionKind::Danger,
                    true,
                    ring.clone(),
                    ACTION_TAB + 10,
                    move || (a)(true),
                )
            };
            let close: Rc<dyn Fn()> = {
                let a = answer.clone();
                Rc::new(move || (a)(false))
            };

            let panel = v_stack((
                modal_title_owned(c.title, close, ring.clone()),
                text(c.message).style(|s| {
                    s.width_full()
                        .color(theme::text())
                        .font_size(theme::font_body())
                        .line_height(1.4)
                        .padding_horiz(modal_pad_h())
                        .padding_vert(theme::scaled(18.0))
                }),
                modal_footer(
                    h_stack((no, yes)).style(|s| s.flex_row().items_center().gap(action_gap())),
                ),
            ))
            // Clicks inside the panel mustn't reach the backdrop's "No".
            .on_click_stop(|_| {})
            .style(|s| panel_style(s).width(modal_w(430.0)));

            // Focus so the shortcuts behind the backdrop stop firing while
            // the question is up (Ctrl+W closing a tab mid-confirm would be
            // a mess), and so Escape lands here.
            // The backdrop's "No" goes on a sibling, not on the focus root: this
            // is a *question*, and floem fires `Click` on the focused view for
            // Space — so Space answered `false` to something the user had not
            // read. See `widgets::dismiss_layer`.
            let backdrop_no = answer.clone();
            crate::widgets::focus_root_with_ring(
                stack((
                    crate::widgets::dismiss_layer(move || (backdrop_no)(false)),
                    panel,
                )),
                ring,
            )
            .on_key_down(Key::Named(NamedKey::Escape), |_| true, {
                let a = answer.clone();
                move |_| (a)(false)
            })
            .style(|s| {
                s.size_full()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .background(theme::modal_backdrop())
            })
            .into_any()
        },
    )
    .style(move |s| {
        if confirm.get().is_some() {
            s.absolute().inset(0.0)
        } else {
            s
        }
    })
}

/// The shared error modal: the full text of an error too long for the surface
/// that raised it, or of one with no surface of its own (a failed save, a
/// recovered config file, a refusal to run). The standard titled panel with its
/// ✕, the text centered and scrollable; the ✕, click-away and Escape all close.
///
/// The editor error bar supplies no text and falls back to the active tab's
/// error; every other surface hands over a [`ModalError`], whose source decides
/// which of "Explain" and "AI fix" the footer offers
/// ([`ErrorModalContent::resolve`]).
///
/// [`ModalError`]: schemaic_core::model::ModalError
/// [`ErrorModalContent::resolve`]: schemaic_core::model::ErrorModalContent::resolve
pub(crate) fn error_modal_overlay(ui: Ui) -> impl IntoView {
    let open = ui.overlay.error_modal_open;
    let text_override = ui.overlay.error_modal_text;
    let tabs = ui.tabs_ui.tabs;
    let active = ui.tabs_ui.active;
    // "Explain" goes straight to the chat panel — no request signal, unlike the
    // fix: the panel is the workspace's, not the editor pane's, so this overlay
    // can reach it the same way the schema tree's own AI explain does.
    let ai_send = ui.ai_actions.send.clone();
    let ai_enabled = ui.ai.enabled;
    let right_panel = ui.layout.right_panel;
    let connections = ui.conn.connections;

    dyn_container(
        move || open.get(),
        move |is_open| {
            if !is_open {
                return empty().into_any();
            }
            // A commit error (grid) supplies its text directly; otherwise fall back
            // to the active tab's full query error (editor error bar).
            let tab =
                tabs.with_untracked(|v| v.iter().find(|t| t.id == active.get_untracked()).copied());
            let tab_error = tab.map(|t| t.shown_result()).and_then(|st| match st {
                QueryState::Failed(m) => Some(m),
                _ => None,
            });
            // "AI fix" belongs to a **statement** error and "Explain" to the
            // server's words; Schemaic's own notices get neither. Which one an
            // override is, its surface said when it handed it over, and the tab
            // fallback carries the source its run failed with — a rejected
            // statement is the one `intel::error_fix_range` scopes, a run refused
            // before sending is Schemaic's own. Every action is withheld when
            // the modal was opened on nothing at all, a state it can reach: a
            // live "Explain" would send the model the words "No error." to
            // account for.
            //
            // **And a kept (pinned) failure earns neither**, the bar's rule
            // asked through the same function: both actions resolve against
            // the current buffer, and a pin's message is a snapshot of a
            // statement that may no longer be in it.
            let kept = tab.is_some_and(|t| t.shown_frozen());
            let offers =
                ErrorModalContent::resolve_kept(text_override.get_untracked(), tab_error, kept);
            let ErrorModalContent {
                shown,
                explain: explain_error,
                fix: fixable_error,
            } = offers.clone();
            // Neither action while the assistant is off — the error is still
            // shown in full, which is what the modal is for.
            let (explain_error, fixable_error) = if ai_enabled.get_untracked() {
                (explain_error, fixable_error)
            } else {
                (None, None)
            };
            let msg = shown.unwrap_or_else(|| tr!("error-modal-none"));
            let has_actions = explain_error.is_some() || fixable_error.is_some();

            // Closing clears the text override so the next open (e.g. the editor's
            // "View") falls back to the tab error again.
            let close = move || {
                open.set(false);
                text_override.set(None);
            };

            // The same "AI fix" the error bar offers, for the reader who opened
            // the full text to work out what the server meant — which is where
            // this modal used to end. It routes through `Tab::fix_req` because
            // the Ctrl+K state it drives belongs to the editor pane, and it hands
            // over `msg` — the error *this modal is showing* — rather than
            // asking the pane to look up whatever the tab holds by then.
            //
            // **Not `err_fix_btn`**, which the error bar paints these words in:
            // that colour is chosen against the bar's red fill (the audit lists
            // the pair as exactly that) and is a pale pink — on the light theme's
            // panel it would be all but invisible. `accent` is the panel's own
            // action colour.
            // Explain first, then AI fix — left to right as they sit, so the
            // first Tab lands on the action that only reads.
            let ring = crate::widgets::FocusRing::new();
            let fix = if let Some(err) = fixable_error.clone() {
                crate::widgets::sparkle_action(
                    tr!("error-modal-ai-fix"),
                    theme::accent,
                    theme::accent_hover,
                    Some((ring.clone(), ACTION_TAB + 10)),
                    move || {
                        // **Close first.** Signals notify synchronously, so
                        // the request runs the pane's effect on the spot —
                        // opening Ctrl+K and giving its field focus. Setting
                        // it first left that focus to be decided by the
                        // teardown of this modal's own `focus_root`, which
                        // then happened afterwards.
                        close();
                        if let Some(t) = tab {
                            t.fix_req.set(Some(err.clone()));
                        }
                    },
                )
                .style(|s| s.margin_left(theme::scaled(16.0)))
                .into_any()
            } else {
                empty().into_any()
            };

            // **Explain is offered for every error the server raised**, where the
            // fix is offered for one kind. A fix needs a statement to rewrite; an
            // explanation needs nothing but the server's words, and a failed
            // commit or a refused connection are exactly the ones whose modal is
            // otherwise a wall of text with nothing to do about it. It is not
            // offered on Schemaic's own notices — "connections.json was missing"
            // already says everything a model could. The statement rides along
            // only when there is one, and it is `error_fix_range`'s choice of
            // statement so the two actions are talking about the same one.
            let explain = if let Some(explain_msg) = explain_error {
                let ai_send = ai_send.clone();
                // The **tab's** connection decides how much of the error may leave
                // the machine, not the active one — a tab keeps the connection it
                // was opened on. Same lookup as the dialect two lines down, which
                // is why they are read together.
                let ai_data = tab
                    .and_then(|t| {
                        connections.with_untracked(|cs| {
                            cs.iter()
                                .find(|c| c.id == t.conn_id.get_untracked())
                                .and_then(|c| c.ai_data)
                        })
                    })
                    .unwrap_or_default();
                // The bar's rule, asked of the same method.
                let statement = tab.and_then(|tab| {
                    let dialect = connections
                        .with_untracked(|cs| {
                            cs.iter()
                                .find(|c| c.id == tab.conn_id.get_untracked())
                                .map(|c| schemaic_core::intel::SqlDialect::from_db_type(&c.db_type))
                        })
                        .unwrap_or_default();
                    tab.query.with_untracked(|sql| {
                        let (lo, hi) = offers.explain_range(sql, dialect)?;
                        sql.get(lo..hi).map(str::to_string)
                    })
                });
                crate::widgets::sparkle_action(
                    tr!("error-modal-explain"),
                    theme::accent,
                    theme::accent_hover,
                    Some((ring.clone(), ACTION_TAB)),
                    {
                        move || {
                            let Some(p) = schemaic_core::prompt::explain_error_prompt(
                                statement.as_deref(),
                                &explain_msg,
                                ai_data,
                            ) else {
                                return;
                            };
                            // Close before revealing, for the reason the fix does:
                            // the panel takes the keyboard when it opens.
                            close();
                            crate::reveal_ai_panel(right_panel);
                            (ai_send)(p);
                        }
                    },
                )
                .into_any()
            } else {
                empty().into_any()
            };

            let actions = container(h_stack((explain, fix)).style(|s| s.flex_row().items_center()))
                .style(move |s| {
                    s.width_full()
                        .justify_end()
                        .apply_if(has_actions, |s| s.margin_top(theme::scaled(14.0)))
                });

            // Fixed text width so the error wraps (a `scroll` gives its child
            // unbounded width otherwise). Must stay UNDER the scroll's content
            // area = panel 500 − 40 body padding − 2 border = 458; wider triggers
            // a few-px horizontal scrollbar. `min_height` keeps the modal ~500×220
            // for short errors, title row included; it grows to `max_height`
            // then scrolls if long.
            let body = v_stack((
                autohide(scroll(text(msg).style(|s| {
                    s.width(theme::scaled(450.0))
                        .color(theme::error())
                        .font_size(theme::font_body())
                        .line_height(1.4)
                })))
                .style(|s| {
                    s.width_full()
                        .min_height(theme::scaled(120.0))
                        .max_height(modal_body_h(360.0))
                }),
                actions,
            ))
            .style(|s| s.width_full().padding(theme::scaled(20.0)));
            // The ✕ every other modal wears, closing through the same `close` as
            // click-away and Escape so the three exits cannot disagree. It joins
            // the ring, which on a notice with no actions makes it the only stop.
            let panel = v_stack((
                modal_title_owned(tr!("error-modal-title"), Rc::new(close), ring.clone()),
                body,
            ))
            .on_click_stop(|_| {})
            .style(|s| {
                panel_style(s)
                    .width(modal_w(500.0))
                    .border_color(theme::modal_border())
            });
            crate::widgets::focus_root_with_ring(
                stack((crate::widgets::dismiss_layer(close), panel)),
                ring,
            )
            .on_key_down(Key::Named(NamedKey::Escape), |_| true, move |_| close())
            .style(|s| {
                s.size_full()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .background(theme::modal_backdrop())
            })
            .into_any()
        },
    )
    .style(move |s| {
        if open.get() {
            s.absolute().inset(0.0)
        } else {
            s
        }
    })
}

/// What one Find-Anywhere hit points at.
#[derive(Clone)]
enum FindTarget {
    /// A table (`column: None`) or a specific column within one. Activating
    /// either opens the table.
    Table {
        source: TableSource,
        column: Option<String>,
    },
    /// A PostgreSQL standalone object — enum / domain / sequence. Activating it
    /// opens the object editor, which is exactly what Enter on its schema-tree
    /// row does; the palette is a second way to reach a row, not a second set of
    /// verbs.
    ///
    /// The `ObjectItem` is captured here rather than re-resolved on activation,
    /// for the same reason the tree's own row captures it: the result list is
    /// rebuilt whenever any database's schema signal changes, so a captured item
    /// is no more stale than the row you would have clicked.
    Object {
        database: String,
        item: schemaic_core::schema::ObjectItem,
    },
}

/// One Find-Anywhere hit: what it points at, plus the schema-style icon for it.
#[derive(Clone)]
struct FindHit {
    target: FindTarget,
    icon: ResultIcon,
}

/// The two forms of one Find-Anywhere query: lowercased for the name tiers,
/// whose predicate takes a lowered needle, and as typed for the body tier,
/// whose match folds case itself — `İ` lowercases to two characters and `ẞ`
/// to a narrower one, so a lowered term no longer lines up with text spelled
/// as typed (`body_search::body_hits_where`). Both trimmed.
struct FindNeedles {
    name: String,
    body: String,
}

impl FindNeedles {
    fn of(typed: &str) -> FindNeedles {
        let body = typed.trim().to_string();
        FindNeedles {
            name: body.to_lowercase(),
            body,
        }
    }
}

fn find_matches(
    db_nodes: RwSignal<Vec<ConnNode>>,
    hidden: Memo<HashSet<String>>,
    needles: &FindNeedles,
    limit: usize,
    body_limit: usize,
) -> (Vec<FindHit>, Vec<BodyFindHit>) {
    // `with_untracked`, not `get_untracked`: this runs on **every keystroke**
    // (the palette is deliberately undebounced, unlike the schema tree's filter
    // box), and `get` is documented as "try to *clone* and return" — so the two
    // reads here allocated and freed a whole `HashSet<String>` and a whole
    // `Vec<ConnNode>`, two `String`s per node, per character typed. On the one
    // path docs/architecture.md names for both rules. `lookup_object` twenty lines below
    // already did it this way.
    let mut loaded: Vec<(String, std::sync::Arc<schemaic_core::schema::DbSchema>)> = Vec::new();
    hidden.with_untracked(|hidden| {
        db_nodes.with_untracked(|nodes| {
            for node in nodes {
                // **The predicate, not a second spelling of it.** They agree
                // today (`db_visible` *is* `!hidden.contains(…)`), and the
                // palette is the surface `core::db_hidden`'s module doc names
                // first among those a hidden database must disappear from — so
                // it is the one that would silently stop following the rule if
                // the rule ever grew a clause (an active-database exception, a
                // case-insensitive match, a per-namespace key).
                if !db_visible(hidden, &node.database) {
                    continue;
                }
                if let SchemaState::Loaded(schema) = node.schema.get_untracked() {
                    loaded.push((node.database.clone(), schema));
                }
            }
        })
    });
    let dbs = || loaded.iter().map(|(db, s)| (db.as_str(), s.as_ref()));
    // The same visible, loaded databases for both lists: a body hit in a
    // hidden database would be the leak `db_visible` above exists to close.
    (
        matches_across(dbs(), &needles.name, limit),
        body_matches_across(dbs(), &needles.body, body_limit),
    )
}

/// Every visible database's hits, merged under a per-database share of `limit`.
///
/// **The cap was spent first-come, by database.** `find_matches` walked the
/// databases in `db_nodes` order and stopped at the first one to fill the list,
/// so on a connection holding `analytics` (400 tables, many carrying `order`)
/// and `shop` (20 tables, one of them literally named `orders`), typing
/// `orders` returned eighty rows of `analytics` and **`shop.orders` was not in
/// the list at all** — an exact match on the term typed in full, unreachable by
/// typing more, since a longer prefix cannot narrow `analytics` faster than it
/// narrows `shop`. Hiding `analytics` was the only way to see it.
///
/// This is [`pass_shares`]' own stated failure one level up: its doc says
/// ordering alone "decided which category could crowd the others out … Neither
/// is a *wrong* result — each is an absent one, for something the user typed
/// precisely." The same sentence describes the per-database case, and the share
/// mechanism it introduced was applied only *within* one database.
///
/// So every database is asked — the early return is gone — and the buckets are
/// merged by a share.
///
/// **Each is asked for its share, not for the whole list**, which is what bounds
/// the work the removed early return used to bound. Asking every database for
/// `limit` meant a flooded one collected and dropped 80 hits so the merge could
/// take 8 of them; the budget it is actually allowed is known before the walk,
/// so it is what it gets. A second sweep re-asks the databases that filled their
/// share, and only while the merged list still has room — so "one database can
/// still fill the list on its own" survives, and in the case where every
/// database is capped the first sweep already reaches `limit` and the second
/// does not run.
///
/// **What this does not bound, honestly:** a database in which the needle
/// matches *nothing* is still walked end to end, because [`schema_hits`]' passes
/// break on hits collected and there are none. That is inherent to "every
/// database gets a fair chance" — the property `7bc6e69` added and this keeps —
/// and the only ways past it are an item budget (which brings back absent
/// results, the defect that commit fixed) or debouncing, which this palette
/// deliberately does not do. The share removes the flooded half of the cost;
/// the empty half is the price of the answer being complete.
fn matches_across<'a>(
    dbs: impl IntoIterator<Item = (&'a str, &'a schemaic_core::schema::DbSchema)>,
    q: &str,
    limit: usize,
) -> Vec<FindHit> {
    let dbs: Vec<_> = dbs.into_iter().collect();
    let share = scan_share(limit, dbs.len());
    let mut buckets: Vec<Vec<FindHit>> = Vec::with_capacity(dbs.len());
    for (database, schema) in &dbs {
        let mut bucket = Vec::new();
        schema_hits(database, schema, q, share, &mut bucket);
        buckets.push(bucket);
    }
    // The leftovers, for the databases that used all of their share. Re-asking
    // re-walks, so it is done only where there is room to fill and only for a
    // database that proved it has more.
    //
    // **A second per-database share, not the whole leftover to the first.** It
    // asked each capped database for `share + room` in turn, so the first one in
    // **catalogue order** took as much of the spare as it had — which is the
    // crowd-out `7bc6e69` set out to end, returned one level up. Ten databases,
    // `limit` 80, three of them holding 50 matches each gave **50 / 22 / 8**
    // instead of 27/27/26; at 200 databases, **50 / 29 / 1**. `db_shares` below
    // cannot compensate, because every `take[i]` is capped by `want[i]` — a
    // bucket that was never allowed to collect more has nothing for the merge to
    // hand back. Catalogue order is not a policy, it is an accident, which is
    // the reason `db_shares` itself gives for its round-robin.
    let mut room = limit.saturating_sub(buckets.iter().map(Vec::len).sum::<usize>());
    if room > 0 {
        let hungry: Vec<usize> = (0..dbs.len())
            .filter(|&i| buckets[i].len() >= share)
            .collect();
        // The same split the first sweep made, over the databases that proved
        // they have more and the room that is actually left.
        let extra = scan_share(room, hungry.len());
        for i in hungry {
            if room == 0 {
                break;
            }
            let (database, schema) = dbs[i];
            let mut more = Vec::new();
            schema_hits(database, schema, q, share + extra.min(room), &mut more);
            room = room.saturating_sub(more.len().saturating_sub(buckets[i].len()));
            buckets[i] = more;
        }
    }
    buckets.retain(|b| !b.is_empty());
    let want: Vec<usize> = buckets.iter().map(Vec::len).collect();
    let take = db_shares(limit, &want);
    let mut out = Vec::with_capacity(take.iter().sum());
    for (bucket, n) in buckets.into_iter().zip(take) {
        out.extend(bucket.into_iter().take(n));
    }
    out
}

/// One Find-Anywhere **body** hit — the fourth tier, below names, objects and
/// columns: an object whose stored definition contains the term
/// ([`schemaic_core::body_search`]).
///
/// Its own type rather than a [`FindTarget`] arm because it is its own list,
/// with its own cap, appended after [`matches_across`]' merged one — a body
/// match is the least precise answer the palette has, so it never takes a
/// share of the rows the name tiers fill.
#[derive(Clone)]
struct BodyFindHit {
    database: String,
    hit: schemaic_core::body_search::BodyHit,
    icon: ResultIcon,
}

/// Every visible database's body hits, at most `limit` in all, merged under
/// [`db_shares`] — the round-robin the name tiers use across databases, for
/// the reason that function gives: catalogue order is an accident, not a
/// policy.
///
/// A routine or event the palette may not open ([`is_palette_target`]) is
/// dropped here, as the object pass drops it — **inside** `body_hits_where`,
/// before a hit counts against the cap, so a schema full of C functions whose
/// link symbols match cannot spend it all on rows that are then thrown away.
/// A trigger's icon is the one its table wears, since the table is what
/// activating the row opens.
///
/// `q` is the term **as typed** (`FindNeedles::body`), not lowercased.
fn body_matches_across<'a>(
    dbs: impl IntoIterator<Item = (&'a str, &'a schemaic_core::schema::DbSchema)>,
    q: &str,
    limit: usize,
) -> Vec<BodyFindHit> {
    use schemaic_core::body_search::{BodyOwner, body_hits_where};
    use schemaic_core::schema::ObjectItem;
    let opens = |owner: &BodyOwner| match owner {
        BodyOwner::Routine(r) => is_palette_target(&ObjectItem::Routine(r.clone())),
        BodyOwner::Event(e) => is_palette_target(&ObjectItem::Event(e.clone())),
        BodyOwner::View { .. } | BodyOwner::Trigger { .. } => true,
    };
    let mut buckets: Vec<Vec<BodyFindHit>> = Vec::new();
    for (database, schema) in dbs {
        let bucket: Vec<BodyFindHit> = body_hits_where(schema, q, limit, opens)
            .into_iter()
            .map(|hit| {
                let icon = match &hit.owner {
                    BodyOwner::View { .. } => {
                        ResultIcon::Relation(schemaic_core::schema::TableShape::View)
                    }
                    BodyOwner::Routine(r) => {
                        ResultIcon::Object(ObjectItem::Routine(r.clone()).kind())
                    }
                    BodyOwner::Event(e) => ResultIcon::Object(ObjectItem::Event(e.clone()).kind()),
                    BodyOwner::Trigger {
                        schema: ns, table, ..
                    } => schema.find_table(ns.as_deref(), table).map_or(
                        ResultIcon::Relation(schemaic_core::schema::TableShape::Table),
                        table_result_icon,
                    ),
                };
                BodyFindHit {
                    database: database.to_string(),
                    hit,
                    icon,
                }
            })
            .collect();
        if !bucket.is_empty() {
            buckets.push(bucket);
        }
    }
    let want: Vec<usize> = buckets.iter().map(Vec::len).collect();
    let take = db_shares(limit, &want);
    let mut out = Vec::with_capacity(take.iter().sum());
    for (bucket, n) in buckets.into_iter().zip(take) {
        out.extend(bucket.into_iter().take(n));
    }
    out
}

/// How many hits to ask **one** database for on the first sweep.
///
/// `limit` split evenly, floored at one so a connection with more databases than
/// the list has room still asks each of them a real question. Known before the
/// walk, which is the point: it is the budget the merge would have given that
/// database anyway, so collecting more is work whose only consumer is `take(n)`.
fn scan_share(limit: usize, dbs: usize) -> usize {
    if dbs == 0 {
        return limit;
    }
    limit.div_ceil(dbs).max(1)
}

/// How many hits each **database** contributes, given the room in the list.
///
/// **Round-robin for the remainder, not pass order** — the one way this differs
/// from [`pass_shares`], and it differs because the orders mean different
/// things. That function's spare goes in pass order on purpose: names before
/// objects before columns is precision order, so a narrow search fills the list
/// with the most precise matches first. Database order is *catalogue* order and
/// means nothing, so first-come there is not a policy, it is an accident.
///
/// It mattered at the scale this app is sized for. `pass_shares` computes
/// `base = room / want.len()`, which is **zero** the moment there are more
/// buckets than room — every bucket then took nothing in the guaranteed pass and
/// the whole spare went to the earliest buckets. With 80 rows and the 200
/// databases `INTROSPECT_PERMITS` is sized against, that is exactly the
/// crowd-out `7bc6e69` set out to end, returned one level up.
fn db_shares(room: usize, want: &[usize]) -> Vec<usize> {
    let n = want.len();
    if n == 0 {
        return Vec::new();
    }
    let base = room / n;
    let mut take: Vec<usize> = want.iter().map(|&w| w.min(base)).collect();
    let mut left = room - take.iter().sum::<usize>();
    while left > 0 {
        let mut gave = false;
        for (i, &w) in want.iter().enumerate() {
            if left == 0 {
                break;
            }
            if take[i] < w {
                take[i] += 1;
                left -= 1;
                gave = true;
            }
        }
        if !gave {
            break;
        }
    }
    take
}

/// One database's hits, appended to `out`. Returns whether `limit` was reached.
///
/// **No caller stops there any more.** It used to: `find_matches` walked the
/// databases in order and returned at the first one to fill the list, which is
/// how a small database's exact match became unreachable. [`matches_across`]
/// asks every database for at most `limit` hits and merges them under a share,
/// so the answer is discarded — kept only because the per-pass `break`s inside
/// still need `room`, and a caller that wants to know can.
///
/// Split out from [`find_matches`] because that one reads signals and this one is
/// plain data: it is what the tests drive to prove the palette matches the same
/// things the schema tree's filter keeps.
fn schema_hits(
    database: &str,
    schema: &schemaic_core::schema::DbSchema,
    q: &str,
    limit: usize,
    out: &mut Vec<FindHit>,
) -> bool {
    let src = |t: &schemaic_core::schema::TableInfo| {
        TableSource::new(database.to_string(), t.schema.clone(), t.name.clone())
    };
    let room = limit.saturating_sub(out.len());
    if room == 0 {
        return true;
    }
    // Each pass collects into its own bucket, bounded by the room left, and the
    // three are then merged under `pass_shares` — see it for why ordering alone
    // was not enough.
    let mut names: Vec<FindHit> = Vec::new();
    let mut objects: Vec<FindHit> = Vec::new();
    let mut columns: Vec<FindHit> = Vec::new();
    // Pass 1 — table and view *names*, through the **one** search predicate.
    //
    // `schema::object_name_matches`, not an inline `to_lowercase().contains`:
    // this function asked the same question three times and answered it two
    // ways, so a clause added to that predicate — the doc's own hypotheticals
    // are quote-stripping and underscore/camel splitting — would have moved the
    // tree and this function's *object* pass while leaving its name and column
    // passes behind, and the palette would then disagree with the tree and with
    // itself.
    //
    // **Not `TableInfo::matches_search`**, though it is the wrapper that looks
    // right: that one is name *or any column*, which is the schema tree's
    // question — a table shows when a column matches. Here the columns are
    // pass 3's, each as its own `table.column` hit, and folding them into
    // pass 1 would list the table itself for a needle its name does not
    // contain and crowd out the object pass.
    //
    // The empty-needle arm stays here rather than moving into the predicate,
    // which answers `false` for one: "no filter" is each caller's own question,
    // and `find_matches` is never reached with an empty `q` anyway.
    for t in &schema.tables {
        if !(q.is_empty() || schemaic_core::schema::object_name_matches(&t.name, q)) {
            continue;
        }
        names.push(FindHit {
            target: FindTarget::Table {
                source: src(t),
                column: None,
            },
            icon: table_result_icon(t),
        });
        if names.len() >= room {
            break;
        }
    }
    // Pass 2 — the PostgreSQL standalone objects the tree lists in its Types /
    // Domains / Sequences folders. Matched through the *same*
    // `ObjectItem::matches_search` the tree's filter uses, which is the whole
    // point: this arm did not exist, so Ctrl+P for a type you were looking at in
    // the sidebar found nothing.
    //
    // **Before the columns, deliberately.** Columns are the category that floods:
    // one `user_id` foreign key repeated across a hundred tables is a hundred
    // hits, and with the objects appended last they were pushed past `limit`
    // entirely — reproducing the same "a type can't be found" symptom under a new
    // cause. Ordering alone then opened the mirror hole: on a serial-heavy
    // PostgreSQL schema, `id` filled every slot with `*_id_seq` and *no table or
    // column was reachable at all*. Each pass now takes a share (`pass_shares`),
    // so no category can crowd the others out from either side.
    //
    // A non-editable object is skipped — an identity column's counter, whose only
    // activation would be an editor that refuses to open. The tree can list it
    // because a tree row is context: it sits under the table that owns it and says
    // so. A palette row is a destination, and one that goes nowhere is worse than
    // an absent one. Nothing is lost: such a sequence is named after its own
    // table, which the palette does find.
    //
    // `objects_matching` rather than `objects_all` because this runs on **every
    // keystroke**, over every loaded database: the whole-list form cloned every
    // object in the database — an enum's entire value list included — to answer a
    // substring test.
    for kind in schemaic_core::ddl::ObjectKind::ALL {
        let items = if q.is_empty() {
            schema.objects_all(kind)
        } else {
            schema.objects_matching(kind, q)
        };
        for o in items {
            if !is_palette_target(&o) {
                continue;
            }
            objects.push(FindHit {
                target: FindTarget::Object {
                    database: database.to_string(),
                    item: o,
                },
                icon: ResultIcon::Object(kind),
            });
            if objects.len() >= room {
                break;
            }
        }
        if objects.len() >= room {
            break;
        }
    }
    // Pass 3 — columns, each as its own `table.column` hit, still grouped under
    // the table they belong to.
    if !q.is_empty() {
        'cols: for t in &schema.tables {
            for c in &t.columns {
                // The same predicate as Pass 1 and Pass 2, per column — the
                // per-column hit is what stops this using
                // `TableInfo::any_column_matches`, which answers for the table.
                if !schemaic_core::schema::object_name_matches(&c.name, q) {
                    continue;
                }
                columns.push(FindHit {
                    target: FindTarget::Table {
                        source: src(t),
                        column: Some(c.name.clone()),
                    },
                    icon: column_result_icon(t, c),
                });
                if columns.len() >= room {
                    break 'cols;
                }
            }
        }
    }
    let take = pass_shares(room, &[names.len(), objects.len(), columns.len()]);
    for (bucket, n) in [names, objects, columns].into_iter().zip(take) {
        out.extend(bucket.into_iter().take(n));
    }
    out.len() >= limit
}

/// How many hits each of [`schema_hits`]' three passes contributes, given the
/// room left in the result list.
///
/// **A share each, not first-come.** Ordering alone decided which category could
/// crowd the others out, and it did so in both directions: with the objects
/// last, one `user_id` column repeated across a hundred tables pushed every type
/// past the cap; with the objects moved ahead of the columns, a serial-heavy
/// PostgreSQL schema answered `id` with eighty `*_id_seq` rows and no table or
/// column at all. Neither is a *wrong* result — each is an absent one, for
/// something the user typed precisely.
///
/// Each pass is guaranteed `room / 3` if it can use it, and a pass that can't
/// hands its share straight on. The spare then goes in pass order — names,
/// objects, columns — so a narrow search still fills the list with the most
/// precise matches first, and only a search broad enough to overflow ever pays
/// the share.
/// It takes a slice rather than `[usize; 3]` because the same share is now
/// applied a second time, across **databases** — see [`matches_across`], where
/// the bucket count is however many are loaded and visible.
fn pass_shares(room: usize, want: &[usize]) -> Vec<usize> {
    if want.is_empty() {
        return Vec::new();
    }
    let base = room / want.len();
    let mut take = vec![0usize; want.len()];
    let mut left = room;
    for i in 0..want.len() {
        take[i] = want[i].min(base);
        left -= take[i];
    }
    for i in 0..want.len() {
        let extra = (want[i] - take[i]).min(left);
        take[i] += extra;
        left -= extra;
    }
    take
}

#[cfg(test)]
mod object_menu_tests {
    use super::object_entries;
    use schemaic_core::intel::SqlDialect::{MySql, Postgres, Sqlite};
    use schemaic_core::schema::TableShape as Shape;

    /// **A MariaDB sequence is neither**, and every entry that acts on a table
    /// has to be absent for one.
    ///
    /// The catalogue lists it under `TABLE_TYPE = 'SEQUENCE'` beside the real
    /// tables, so it arrived here as "not a view" and was offered Import,
    /// Truncate and *Edit table* over eight internal counter columns whose every
    /// `ALTER TABLE` the server refuses. The three view-only entries have to
    /// stay off too — it is not a view either, which is why the parameter grew a
    /// third state instead of being flipped.
    #[test]
    fn a_sequence_offers_nothing_a_table_or_a_view_offers() {
        // MySQL's dialect, because MariaDB speaks it and is the only engine that
        // has sequences in this shape.
        let e = object_entries(Shape::Sequence, MySql, false);
        assert!(!e.import, "a sequence has nothing to import into");
        assert!(!e.truncate, "a sequence is not a table of rows");
        assert!(!e.edit, "the table designer emits ALTER TABLE on it");
        assert!(!e.triggers, "a sequence carries no trigger");
        assert!(!e.refresh_view, "and it is not a view");
        // The premise: on the same engine a real table does offer them, so the
        // assertions above are about the shape and not about the dialect.
        let t = object_entries(Shape::Table, MySql, false);
        assert!(t.import && t.truncate && t.edit);
    }

    /// **A PostgreSQL foreign table is offered what its server takes.** Its
    /// Drop is `DROP FOREIGN TABLE` and is offered; the designer (whose keys
    /// and indexes the server refuses on one), Truncate (`file_fdw` refuses
    /// it), Import and triggers are not — and neither are its columns' and
    /// keys' shortcuts, which open the same designer.
    #[test]
    fn a_foreign_table_offers_its_drop_and_not_the_designer() {
        let e = object_entries(Shape::ForeignTable, Postgres, false);
        assert!(e.drop, "DROP FOREIGN TABLE is offered");
        assert!(!e.edit && !e.truncate && !e.import && !e.triggers);
        assert!(!e.refresh_view);
        assert_eq!(
            super::object_drop_change(Shape::ForeignTable, false),
            schemaic_core::ddl::Change::DropForeignTable
        );
        let f = super::field_entries(Postgres, Shape::ForeignTable);
        assert!(!f.edit && !f.drop);
        let k = super::key_entries(Postgres, None, Shape::ForeignTable);
        assert!(!k.edit && !k.drop_index && !k.drop_foreign_key);
        // The premise: a PostgreSQL table offers all of them.
        let t = object_entries(Shape::Table, Postgres, false);
        assert!(t.edit && t.truncate && t.drop);
    }

    /// The column and index shortcuts are the second door into the same
    /// designer, and were gated on `!is_view` alone.
    #[test]
    fn a_sequences_columns_and_indexes_are_not_editable_either() {
        let f = super::field_entries(MySql, Shape::Sequence);
        assert!(!f.edit && !f.drop);
        let k = super::key_entries(MySql, None, Shape::Sequence);
        assert!(!k.edit && !k.drop_index && !k.drop_foreign_key);
        // Again the premise, on the same engine.
        assert!(super::field_entries(MySql, Shape::Table).edit);
    }

    /// A table offers all four, on either engine with an emitter.
    #[test]
    fn a_table_offers_everything() {
        for d in [MySql, Postgres] {
            let e = object_entries(Shape::Table, d, false);
            assert!(e.import && e.triggers && e.truncate && e.edit, "{d:?}");
        }
    }

    /// A view is not insertable and owns no rows to delete, on either engine —
    /// so those two entries are **absent**, not dimmed: a missing entry reads as
    /// "not supported", which is what is true.
    #[test]
    fn a_view_never_offers_import_or_truncate() {
        for d in [MySql, Postgres] {
            let e = object_entries(Shape::View, d, false);
            assert!(!e.import, "{d:?}");
            assert!(!e.truncate, "{d:?}");
        }
    }

    /// **The one that isn't uniform.** MySQL's views can't have triggers;
    /// PostgreSQL's can, and that is where `INSTEAD OF` lives — so flattening
    /// this to `!is_view` would remove a live feature from the PG menu.
    #[test]
    fn only_mysql_views_lose_the_triggers_entry() {
        assert!(
            !object_entries(Shape::View, MySql, false).triggers,
            "MySQL view"
        );
        assert!(
            object_entries(Shape::View, Postgres, false).triggers,
            "PostgreSQL view"
        );
    }

    /// A materialized view is excluded even on PostgreSQL: the server refuses
    /// outright (`relation "mv" cannot have triggers`).
    #[test]
    fn a_materialized_view_has_no_triggers_entry() {
        assert!(!object_entries(Shape::View, Postgres, true).triggers);
    }

    /// **The whole table of answers, in one place.** Three separate tests used
    /// to assert `object_entries(…, Sqlite, …).edit`, `.triggers` and so on —
    /// each of which answers the same for every shipping engine, so none of them
    /// could fail for a dialect: delete SQLite's entire capability story and they
    /// stayed green.
    ///
    /// A matrix has content where an isolated `true` has none, because what it
    /// pins is the **shape of the disagreement**: `triggers` and `refresh_view`
    /// are the two entries
    /// where the engines differ (MySQL takes no trigger on a view and a
    /// *materialized* view takes none anywhere; only PostgreSQL has a
    /// materialized view to refresh), and `edit`/`import`/`truncate`
    /// are asserted *and* asserted to be the same everywhere, which is the claim
    /// that would break if a fourth engine were sorted onto the wrong side.
    ///
    /// Every answer here is now computed from a capability rather than stated —
    /// `edit` from `ddl::supports_table_design` or `supports_view_editing`,
    /// `triggers` from `supports_trigger_editing`, `truncate` from
    /// `supports_change` — and each of those is pinned against the emitter in
    /// `core::ddl` (`table_design_is_offered_exactly_where_a_retype_emits` and its
    /// two siblings). This test is what pins the *menu's* half: which question
    /// each entry asks, and about which object.
    #[test]
    fn the_object_menu_matrix_is_the_same_everywhere_except_triggers_and_refresh() {
        for d in [MySql, Postgres, Sqlite] {
            // A base table: everything, on every engine.
            let t = object_entries(Shape::Table, d, false);
            assert!(
                t.edit && t.import && t.truncate && t.triggers,
                "{d:?}: {t:?}"
            );

            // A view: no import, no truncate, and editable everywhere — SQLite
            // included, where every edit is a drop and a create because there is
            // no `CREATE OR REPLACE VIEW`.
            let v = object_entries(Shape::View, d, false);
            assert!(v.edit, "{d:?} view: {v:?}");
            assert!(!v.import && !v.truncate, "{d:?} view: {v:?}");

            // **The one real disagreement.** `INSTEAD OF` lives on PostgreSQL
            // and on SQLite, where it is the only way a view is written to at
            // all. MySQL takes no trigger on a view.
            assert_eq!(v.triggers, d != MySql, "{d:?} view triggers: {v:?}");

            // And a materialized view takes none anywhere: the server refuses
            // outright (`relation "mv" cannot have triggers`).
            assert!(
                !object_entries(Shape::View, d, true).triggers,
                "{d:?} matview"
            );

            // **The second real disagreement, and the narrowest entry here.**
            // `Refresh view` rebuilds *stored* rows, which only a materialized
            // view has and only PostgreSQL can produce — so it is off for a
            // table and for a plain view on every engine, and on for a
            // materialized view on exactly one.
            assert!(!t.refresh_view && !v.refresh_view, "{d:?}: {t:?} {v:?}");
            assert_eq!(
                object_entries(Shape::View, d, true).refresh_view,
                d == Postgres,
                "{d:?} matview refresh"
            );

            // Drop is offered for both shapes on every engine with an emitter.
            assert!(t.drop && v.drop, "{d:?}: {t:?} {v:?}");
        }
    }

    /// **SQL Server's table menu is the table's own changes, and a view's is
    /// Edit and Drop.** Drop was the one entry here not gated on a capability,
    /// and before SQL Server had a `DROP` it was a red enabled item that asked
    /// "This can't be undone" and could only end in a refusal. A table is
    /// offered Edit table and Truncate now that `emit_mssql` writes them; a
    /// view Edit view, now that it writes `CREATE OR ALTER VIEW`; a
    /// materialized view — which the engine does not have — nothing at all. A
    /// table is offered Import now that `import_rows` is written, and both a
    /// table and a plain view Triggers, now that `CREATE OR ALTER TRIGGER` is —
    /// a view's `INSTEAD OF` being how one is written to at all.
    #[test]
    fn sql_server_offers_its_table_changes_and_a_views_drop() {
        use schemaic_core::intel::SqlDialect::MsSql;
        let t = object_entries(Shape::Table, MsSql, false);
        assert!(
            t.edit && t.truncate && t.drop && t.import && t.triggers,
            "{t:?}"
        );
        assert!(!t.refresh_view, "{t:?}");
        for materialized in [false, true] {
            let v = object_entries(Shape::View, MsSql, materialized);
            assert!(
                !v.truncate && !v.import && !v.refresh_view,
                "view (materialized: {materialized}): {v:?}"
            );
            assert_eq!(
                v.triggers, !materialized,
                "view (materialized: {materialized})"
            );
            // The engine has no materialized view, so only a plain one's Edit
            // is a question worth pinning.
            assert!(v.edit || materialized, "view: {v:?}");
            assert_eq!(v.drop, !materialized, "view (materialized: {materialized})");
        }
        // The premise: a MariaDB sequence is still dropped, so the gate is about
        // the engine's emitter and not about the shape.
        assert!(object_entries(Shape::Sequence, MySql, false).drop);
    }

    /// **The standalone objects' Drop asks the same question.** A routine row on
    /// SQL Server (whose routines the tree does list) is offered Drop, since
    /// `DROP PROCEDURE` is emitted there; a type is not, since the engine's
    /// types are not in the tree and no statement for one is written.
    #[test]
    fn a_standalone_objects_drop_is_offered_only_where_its_statement_emits() {
        use schemaic_core::intel::SqlDialect::MsSql;
        use schemaic_core::schema::{EnumInfo, ObjectItem, RoutineInfo};
        let routine = ObjectItem::Routine(std::sync::Arc::new(RoutineInfo {
            name: "f".into(),
            ..Default::default()
        }));
        for d in [MySql, Postgres, MsSql] {
            assert!(super::object_drop_offered(&routine, d), "{d:?}");
        }
        let ty = ObjectItem::Enum(EnumInfo {
            name: "mood".into(),
            ..Default::default()
        });
        assert!(super::object_drop_offered(&ty, Postgres));
        assert!(!super::object_drop_offered(&ty, MsSql));
    }

    /// **Drop database tells the run which database to avoid — the one it
    /// drops** (S1-L1-01): it carried an empty name, so on PostgreSQL the
    /// maintenance connection went to the connection's configured database
    /// first — the very one being dropped — and the server refused to drop
    /// the currently open database.
    #[test]
    fn drop_database_avoids_the_database_it_drops() {
        let ctx = crate::table_designer::EditCtx {
            conn_id: 7,
            dialect: Postgres,
            read_only: false,
            exists: true,
        };
        let on = super::drop_database_target(&ctx, "shop");
        assert_eq!(on.database, "shop");
        assert_eq!((on.conn_id, on.dialect, on.read_only), (7, Postgres, false));
    }
}

#[cfg(test)]
mod create_menu_tests {
    use super::{CreateKind, create_children};
    use schemaic_core::ddl::ObjectKind;
    use schemaic_core::intel::SqlDialect;

    fn labels(dialect: SqlDialect) -> Vec<String> {
        create_children(dialect, false)
            .into_iter()
            .map(|e| e.kind.label())
            .collect()
    }

    /// MySQL has none of the three PostgreSQL standalone objects, so they are
    /// **absent** rather than dimmed: a missing entry reads as "not supported",
    /// a dimmed one as "not here", and offering an entry that fails at apply is
    /// the thing this gate exists to prevent. It *does* have stored routines
    /// and scheduled events, and gets those.
    #[test]
    fn mysql_offers_only_what_it_has() {
        assert_eq!(
            labels(SqlDialect::MySql),
            vec![
                "Table",
                "View",
                "Function",
                "Procedure",
                "Event",
                // **And no `Schema`.** MySQL's `CREATE SCHEMA` is a synonym for
                // `CREATE DATABASE`, so an entry named for the smaller thing
                // would quietly make the larger one — which is the whole reason
                // `supports_namespace_editing` is a second predicate rather than
                // part of the first.
                "Database",
            ]
        );
    }

    /// **DuckDB is offered a table, a view, a sequence, a macro (a function)
    /// and a schema** — `CREATE SCHEMA` there is the namespace, as on
    /// PostgreSQL, and the sequence form leaves out the type, cache and
    /// restart DuckDB's grammar has none of.
    #[test]
    fn duckdb_is_offered_what_it_emits() {
        assert_eq!(
            labels(SqlDialect::DuckDb),
            vec!["Table", "View", "Sequence", "Function", "Schema"]
        );
    }

    /// **SQL Server is offered a table, a view, its four standalone objects,
    /// its routines and both containers** — the Creates whose statements it
    /// emits — and not PostgreSQL's type or domain.
    #[test]
    fn sql_server_is_offered_what_it_emits() {
        assert_eq!(
            labels(SqlDialect::MsSql),
            vec![
                "Table",
                "View",
                "Sequence",
                "Synonym",
                "Alias type",
                "XML schema collection",
                "Function",
                "Procedure",
                "Database",
                "Schema"
            ]
        );
    }

    /// SQLite has no stored routines at all — not an unfinished emitter, an
    /// engine where a function is registered by the host program rather than
    /// stored in the database.
    #[test]
    fn sqlite_is_offered_no_routines() {
        let labels = labels(SqlDialect::Sqlite);
        assert!(!labels.contains(&"Function".to_string()), "{labels:?}");
        assert!(!labels.contains(&"Procedure".to_string()), "{labels:?}");
    }

    /// **The event entry is MySQL's alone.** PostgreSQL's nearest equivalent is
    /// an extension with no `CREATE EVENT` grammar and SQLite has no scheduler,
    /// so the entry is absent there rather than dimmed — the same call the
    /// routine entries make one test up.
    #[test]
    fn only_mysql_is_offered_an_event() {
        assert!(labels(SqlDialect::MySql).contains(&"Event".to_string()));
        for d in [SqlDialect::Postgres, SqlDialect::Sqlite] {
            assert!(!labels(d).contains(&"Event".to_string()), "{d:?}");
        }
    }

    #[test]
    fn postgres_offers_its_standalone_objects_too() {
        assert_eq!(
            labels(SqlDialect::Postgres),
            vec![
                "Table",
                "View",
                "Type",
                "Domain",
                "Sequence",
                "Function",
                "Procedure",
                // The database's own, after everything in a namespace.
                "Extension",
                // The containers last — everything above makes something inside
                // the node the menu was raised on, and these two do not.
                "Database",
                "Schema",
            ]
        );
        let kinds: Vec<CreateKind> = create_children(SqlDialect::Postgres, false)
            .into_iter()
            .map(|e| e.kind)
            .collect();
        assert_eq!(
            kinds,
            vec![
                CreateKind::Table,
                CreateKind::View,
                CreateKind::Object(ObjectKind::Enum),
                CreateKind::Object(ObjectKind::Domain),
                CreateKind::Object(ObjectKind::Sequence),
                CreateKind::Object(ObjectKind::Function),
                CreateKind::Object(ObjectKind::Procedure),
                CreateKind::Extension,
                CreateKind::Database,
                CreateKind::Schema,
            ]
        );
    }

    /// **An extension is PostgreSQL's alone** (`ddl::supports_extensions`), so
    /// the entry is absent elsewhere rather than dimmed.
    #[test]
    fn only_postgres_is_offered_an_extension() {
        for d in [SqlDialect::MySql, SqlDialect::Sqlite, SqlDialect::MsSql] {
            assert!(!labels(d).contains(&"Extension".to_string()), "{d:?}");
        }
    }

    /// **A namespace is offered where `CREATE SCHEMA` makes one** — PostgreSQL
    /// and SQL Server — and the pair is what the two capabilities are for: on
    /// MySQL a `Schema` entry would make a database, and on SQLite neither
    /// exists at all — a database there is a file, which is the connection
    /// form's business and not a DDL preview's.
    #[test]
    fn only_the_engines_with_namespaces_are_offered_one() {
        for d in [SqlDialect::Postgres, SqlDialect::MsSql] {
            assert!(labels(d).contains(&"Schema".to_string()), "{d:?}");
        }
        for d in [SqlDialect::MySql, SqlDialect::Sqlite] {
            assert!(!labels(d).contains(&"Schema".to_string()), "{d:?}");
        }
        assert!(labels(SqlDialect::MySql).contains(&"Database".to_string()));
        assert!(!labels(SqlDialect::Sqlite).contains(&"Database".to_string()));
    }

    /// The gate that matters if it drifts: every one of these opens an editor
    /// that ends at a live `run_ddl`.
    #[test]
    fn a_read_only_connection_can_create_nothing() {
        for d in [SqlDialect::MySql, SqlDialect::Postgres] {
            let entries = create_children(d, true);
            assert!(!entries.is_empty());
            assert!(entries.iter().all(|e| e.disabled), "{d:?}");
        }
        assert!(
            create_children(SqlDialect::Postgres, false)
                .iter()
                .all(|e| !e.disabled)
        );
    }
}

#[cfg(test)]
mod find_tests {
    use super::{FindHit, FindTarget, schema_hits};
    use schemaic_core::ddl::ObjectKind;
    use schemaic_core::schema::{
        DbSchema, DomainInfo, EnumInfo, SequenceInfo, SequenceOwner, TableInfo,
    };

    fn fixture() -> DbSchema {
        DbSchema {
            tables: vec![TableInfo {
                name: "orders".into(),
                schema: Some("public".into()),
                columns: vec![schemaic_core::schema::ColumnInfo {
                    name: "order_ref".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            enums: vec![
                EnumInfo {
                    name: "order_status".into(),
                    schema: Some("public".into()),
                    values: vec!["shipped".into()],
                    comment: None,
                },
                EnumInfo {
                    name: "mood".into(),
                    schema: Some("sales".into()),
                    values: vec![],
                    comment: None,
                },
            ],
            domains: vec![DomainInfo {
                name: "order_email".into(),
                schema: Some("public".into()),
                base_type: "text".into(),
                ..Default::default()
            }],
            sequences: vec![
                SequenceInfo {
                    name: "order_counter".into(),
                    schema: Some("public".into()),
                    ..Default::default()
                },
                // An identity column's counter: listed by the tree, never a
                // palette destination.
                SequenceInfo {
                    name: "orders_id_seq".into(),
                    schema: Some("public".into()),
                    owned_by: Some(SequenceOwner {
                        table: "orders".into(),
                        column: "id".into(),
                        internal: true,
                    }),
                    ..Default::default()
                },
            ],
            routines: vec![
                std::sync::Arc::new(schemaic_core::schema::RoutineInfo {
                    name: "order_total".into(),
                    schema: Some("public".into()),
                    returns: "numeric".into(),
                    language: "sql".into(),
                    ..Default::default()
                }),
                std::sync::Arc::new(schemaic_core::schema::RoutineInfo {
                    name: "reorder".into(),
                    schema: Some("public".into()),
                    kind: schemaic_core::schema::RoutineKind::Procedure,
                    language: "plpgsql".into(),
                    ..Default::default()
                }),
                // A C function: listed by the tree, never a palette destination —
                // the second case of the internal-sequence rule below, and the
                // reason the two surfaces have to be compared over *every* kind.
                std::sync::Arc::new(schemaic_core::schema::RoutineInfo {
                    name: "order_hash".into(),
                    schema: Some("public".into()),
                    returns: "bigint".into(),
                    language: "c".into(),
                    ..Default::default()
                }),
            ],
            ..Default::default()
        }
    }

    fn hits(q: &str) -> Vec<FindHit> {
        let mut out = Vec::new();
        schema_hits("shop", &fixture(), q, 80, &mut out);
        out
    }

    fn object_names(q: &str) -> Vec<String> {
        hits(q)
            .into_iter()
            .filter_map(|h| match h.target {
                FindTarget::Object { item, .. } => Some(item.name().to_string()),
                _ => None,
            })
            .collect()
    }

    /// Every row in order, tagged by category — what the ordering tests read.
    fn labels_of(hits: Vec<FindHit>) -> Vec<String> {
        hits.into_iter()
            .map(|h| match h.target {
                FindTarget::Table {
                    source,
                    column: None,
                } => format!("table:{}", source.table),
                FindTarget::Table {
                    column: Some(c), ..
                } => format!("column:{c}"),
                FindTarget::Object { item, .. } => format!("object:{}", item.name()),
            })
            .collect()
    }

    /// The bug: the palette walked only `schema.tables`, so on a PostgreSQL
    /// connection none of the three object kinds could be found at all.
    #[test]
    fn every_standalone_object_kind_is_findable() {
        assert_eq!(object_names("order_status"), vec!["order_status"]);
        assert_eq!(object_names("order_email"), vec!["order_email"]);
        assert_eq!(object_names("order_counter"), vec!["order_counter"]);
    }

    /// One term reaching a table, every object kind and a column, in the
    /// order the palette commits to: **names, then objects, then columns.**
    #[test]
    fn a_database_lists_table_names_then_objects_then_columns() {
        assert_eq!(
            labels_of(hits("order")),
            vec![
                "table:orders",
                // types, domains, sequences, functions, procedures — the tree's
                // folder order, which is `ObjectKind::ALL`'s order.
                "object:order_status",
                "object:order_email",
                "object:order_counter",
                "object:order_total",
                "object:reorder",
                // …and never `order_hash`, the C function: it matches the term
                // and is not a destination, the same call the internal sequence
                // gets.
                "column:order_ref",
            ]
        );
    }

    /// Why objects come before columns. Columns are the category that floods —
    /// one `user_id` foreign key across every table is one hit per table — and
    /// with objects appended last they were pushed past the result cap entirely,
    /// so `user_role` could not be found however precisely you typed it. That is
    /// the same "Ctrl+P for a type finds nothing" symptom this feature exists to
    /// fix, arriving by a different route.
    #[test]
    fn an_object_survives_a_flood_of_column_matches() {
        let flooded = DbSchema {
            tables: (0..20)
                .map(|i| TableInfo {
                    name: format!("t{i}"),
                    schema: Some("public".into()),
                    columns: vec![schemaic_core::schema::ColumnInfo {
                        name: "user_id".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                })
                .collect(),
            enums: vec![EnumInfo {
                name: "user_role".into(),
                schema: Some("public".into()),
                values: vec![],
                comment: None,
            }],
            ..Default::default()
        };
        // A cap far below the number of matching columns: the enum must still be
        // in the results, and ahead of them.
        let mut out = Vec::new();
        schema_hits("shop", &flooded, "user", 5, &mut out);
        let labels = labels_of(out);
        assert_eq!(
            labels.first().map(String::as_str),
            Some("object:user_role"),
            "the object must not be crowded out, got {labels:?}"
        );
        assert_eq!(labels.len(), 5, "the cap is still honoured");
    }

    /// **The mirror of the test above**, which the fix for it opened: moving the
    /// objects ahead of the columns let *them* fill the list. On a serial-heavy
    /// PostgreSQL schema, `id` answered with nothing but `*_id_seq` rows — the
    /// same "typed it precisely, found nothing" symptom, from the other side.
    #[test]
    fn a_flood_of_sequences_does_not_crowd_out_tables_and_columns() {
        let flooded = DbSchema {
            tables: vec![TableInfo {
                name: "id_map".into(),
                schema: Some("public".into()),
                columns: vec![schemaic_core::schema::ColumnInfo {
                    name: "id".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            sequences: (0..40)
                .map(|i| SequenceInfo {
                    name: format!("t{i}_id_seq"),
                    schema: Some("public".into()),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let mut out = Vec::new();
        schema_hits("shop", &flooded, "id", 9, &mut out);
        let labels = labels_of(out);
        assert_eq!(labels.len(), 9, "the cap is still honoured");
        assert!(
            labels.iter().any(|l| l.starts_with("table:")),
            "the table must survive the sequences, got {labels:?}"
        );
        assert!(
            labels.iter().any(|l| l.starts_with("column:")),
            "so must the column, got {labels:?}"
        );
    }

    /// **A later database's exact match is reachable.** The cap used to be
    /// spent first-come: `find_matches` walked the databases in `db_nodes`
    /// order and returned at the first one to fill the list, so a connection
    /// holding a large `analytics` before a small `shop` answered `orders` with
    /// eighty `analytics` rows and no `shop.orders` — an exact name match on
    /// the term typed in full, unreachable by typing more.
    #[test]
    fn a_later_databases_exact_match_is_not_crowded_out() {
        let flood = DbSchema {
            tables: (0..200)
                .map(|i| TableInfo {
                    name: format!("orders_part_{i}"),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let small = DbSchema {
            tables: vec![TableInfo {
                name: "orders".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let hits = super::matches_across([("analytics", &flood), ("shop", &small)], "orders", 80);
        assert_eq!(hits.len(), 80, "the list is still full");
        let names: Vec<String> = hits
            .iter()
            .map(|h| match &h.target {
                FindTarget::Table { source, .. } => format!("{}.{}", source.database, source.table),
                FindTarget::Object { database, item } => format!("{database}.{}", item.name()),
            })
            .collect();
        assert!(
            names.contains(&"shop.orders".to_string()),
            "the small database's exact match was crowded out: {names:?}"
        );
        // The large one still gets the lion's share of what is left, so this is
        // a share and not a round-robin that starves it.
        assert!(
            names.iter().filter(|n| n.starts_with("analytics.")).count() >= 40,
            "{names:?}"
        );
    }

    /// **The *leftover* is shared too, and it was first-come in catalogue
    /// order.**
    ///
    /// The second sweep asked each capped database for `share + room` in turn,
    /// so the first one to fill its share took as much of the spare as it had.
    /// Ten databases, `limit` 80, three of them holding 50 matches each gave
    /// **50 / 22 / 8** instead of 27/27/26; at 200 databases, **50 / 29 / 1**.
    /// `db_shares` cannot compensate — every `take[i]` is capped by `want[i]`,
    /// and a bucket that was never allowed to collect more has nothing for the
    /// merge to hand back.
    ///
    /// Driven through `matches_across` rather than `db_shares`, which is where
    /// the defect is: nothing calls that function with a mixed bucket population
    /// today, so
    /// `a_databases_share_does_not_collapse_to_first_come` tests it against the
    /// one bucket shape the second sweep could not produce.
    #[test]
    fn the_leftover_budget_is_shared_rather_than_taken_by_the_first_database() {
        let fifty = |tag: &str| DbSchema {
            tables: (0..50)
                .map(|i| TableInfo {
                    name: format!("orders_{tag}_{i}"),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let (a, b, c) = (fifty("a"), fifty("b"), fifty("c"));
        let empty = DbSchema::default();
        // Three flooded databases in catalogue order, then seven with nothing.
        let mut dbs: Vec<(&str, &DbSchema)> = vec![("a_db", &a), ("b_db", &b), ("c_db", &c)];
        for name in ["d", "e", "f", "g", "h", "i", "j"] {
            dbs.push((name, &empty));
        }
        let hits = super::matches_across(dbs, "orders", 80);
        assert_eq!(hits.len(), 80, "the list is still full");
        let count = |tag: &str| {
            hits.iter()
                .filter(|h| match &h.target {
                    FindTarget::Table { source, .. } => source.table.contains(&format!("_{tag}_")),
                    FindTarget::Object { .. } => false,
                })
                .count()
        };
        let (na, nb, nc) = (count("a"), count("b"), count("c"));
        assert_eq!(na + nb + nc, 80, "{na}/{nb}/{nc}");
        // Even to within the remainder, rather than 50/22/8.
        assert!(
            [na, nb, nc].iter().all(|&n| (26..=27).contains(&n)),
            "the first database in catalogue order took the leftover: {na}/{nb}/{nc}"
        );
    }

    /// One database alone still fills the list — the share must not cap a
    /// single database at a fraction of `limit`.
    #[test]
    fn one_database_still_fills_the_list() {
        let flood = DbSchema {
            tables: (0..200)
                .map(|i| TableInfo {
                    name: format!("orders_part_{i}"),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        assert_eq!(
            super::matches_across([("analytics", &flood)], "orders", 80).len(),
            80
        );
        // And no database at all is not a panic.
        assert!(super::matches_across([], "orders", 80).is_empty());
    }

    /// The body tier as the palette composes it: core's hits per database,
    /// the editor gate applied to each routine, and the databases sharing the
    /// cap rather than the first in catalogue order taking all of it.
    #[test]
    fn body_hits_share_the_cap_and_skip_what_cannot_be_opened() {
        use schemaic_core::body_search::BodyOwner;
        use schemaic_core::schema::RoutineInfo;
        use std::sync::Arc;
        let routine = |name: &str, language: &str| {
            Arc::new(RoutineInfo {
                name: name.into(),
                language: language.into(),
                body: "UPDATE ledger SET n = n + 1".into(),
                ..Default::default()
            })
        };
        let flood = DbSchema {
            routines: (0..60).map(|i| routine(&format!("f{i}"), "sql")).collect(),
            ..Default::default()
        };
        let small = DbSchema {
            routines: vec![routine("post", "plpgsql"), routine("linked", "c")],
            ..Default::default()
        };
        let hits = super::body_matches_across([("big", &flood), ("shop", &small)], "ledger", 50);
        assert_eq!(hits.len(), 50, "the cap holds across databases");
        let names: Vec<String> = hits
            .iter()
            .map(|b| match &b.hit.owner {
                BodyOwner::Routine(r) => format!("{}.{}", b.database, r.name),
                _ => unreachable!("only routines here"),
            })
            .collect();
        assert!(names.contains(&"shop.post".to_string()), "{names:?}");
        // A C function's body is a link symbol and its editor refuses to open,
        // so its row would go nowhere.
        assert!(!names.contains(&"shop.linked".to_string()), "{names:?}");
        // Too short a term searches no body at all.
        assert!(super::body_matches_across([("shop", &small)], "le", 50).is_empty());
    }

    /// **Routines the palette cannot open do not spend the cap.** A legacy
    /// PostGIS install puts hundreds of C functions in `public`, each `prosrc`
    /// a link symbol like `geography_distance`, and the fifty they filled were
    /// all dropped afterwards — leaving the user's own routine that mentions
    /// `geography`, sorted after them, unlisted and the tier empty.
    #[test]
    fn routines_that_cannot_be_opened_do_not_spend_the_body_cap() {
        use schemaic_core::schema::RoutineInfo;
        use std::sync::Arc;
        let mut routines: Vec<Arc<RoutineInfo>> = (0..60)
            .map(|i| {
                Arc::new(RoutineInfo {
                    name: format!("st_f{i:02}"),
                    language: "c".into(),
                    body: "geography_distance".into(),
                    ..Default::default()
                })
            })
            .collect();
        routines.push(Arc::new(RoutineInfo {
            name: "zz_nearest_shop".into(),
            language: "plpgsql".into(),
            body: "BEGIN RETURN ST_Distance(a::geography, b); END".into(),
            ..Default::default()
        }));
        let gis = DbSchema {
            routines,
            ..Default::default()
        };
        let hits = super::body_matches_across([("gis", &gis)], "geography", 50);
        assert_eq!(hits.len(), 1, "only the routine that opens");
        assert!(super::body_matches_across([("gis", &gis)], "geography", 0).is_empty());
    }

    /// **The body tier gets the term as typed.** The palette lowercases its
    /// query for the name predicate, and `İ` lowercases to two characters and
    /// `ẞ` to a narrower one — so the lowered term matched nothing a body
    /// spells exactly as typed.
    #[test]
    fn a_body_is_found_by_a_capital_that_lowercases_wider_or_narrower() {
        use schemaic_core::schema::RoutineInfo;
        use std::sync::Arc;
        let s = DbSchema {
            routines: vec![
                Arc::new(RoutineInfo {
                    name: "by_city".into(),
                    language: "plpgsql".into(),
                    body: "SELECT * FROM shops WHERE city = 'İstanbul'".into(),
                    ..Default::default()
                }),
                Arc::new(RoutineInfo {
                    name: "by_street".into(),
                    language: "plpgsql".into(),
                    body: "SELECT * FROM shops WHERE street = 'HAUPTSTRAẞE'".into(),
                    ..Default::default()
                }),
            ],
            ..Default::default()
        };
        for typed in ["İstanbul", "  STRAẞE "] {
            // What `build_items` hands the body tier, from what was typed.
            let needles = super::FindNeedles::of(typed);
            assert_eq!(
                super::body_matches_across([("shop", &s)], &needles.body, 50).len(),
                1,
                "{typed}"
            );
        }
    }

    /// Each pass is guaranteed its third if it can use it; a pass with nothing to
    /// show hands its share on, and the spare goes in pass order, so a narrow
    /// search still fills the list with the most precise matches first.
    #[test]
    fn each_pass_gets_a_share_and_the_spare_goes_in_order() {
        use super::pass_shares;
        // Everything fits: nothing is capped.
        assert_eq!(pass_shares(80, &[2, 3, 4]), [2, 3, 4]);
        // One category floods; the others keep their share, and the spare left
        // by a pass that couldn't fill its own goes to the earlier of the two.
        assert_eq!(pass_shares(9, &[1, 40, 40]), [1, 5, 3]);
        assert_eq!(pass_shares(9, &[40, 40, 40]), [3, 3, 3]);
        // A pass with nothing hands its share on, in pass order.
        assert_eq!(pass_shares(9, &[0, 0, 40]), [0, 0, 9]);
        assert_eq!(pass_shares(9, &[40, 0, 40]), [6, 0, 3]);
        // Degenerate rooms don't over-allocate.
        assert_eq!(pass_shares(0, &[5, 5, 5]), [0, 0, 0]);
        assert_eq!(pass_shares(2, &[5, 5, 5]), [2, 0, 0]);
    }

    /// **The database split is fair where the pass split is ordered**, and the
    /// difference shows up exactly where it matters.
    ///
    /// `pass_shares` computes `base = room / want.len()`, which is zero the
    /// moment there are more buckets than room — every bucket then takes nothing
    /// in the guaranteed pass and the whole spare goes to the earliest ones. For
    /// the three passes that is a policy (names before objects before columns is
    /// precision order, and the doc says so). For databases it is catalogue
    /// order, which means nothing, and at the 200-database scale this app is
    /// sized for it is the crowd-out `7bc6e69` set out to end, one level up.
    #[test]
    fn a_databases_share_does_not_collapse_to_first_come() {
        use super::{db_shares, pass_shares};

        // The shape of the defect, at the scale it bites: 200 databases with
        // plenty to offer each, and a list of 80.
        let want = vec![40usize; 200];
        assert_eq!(
            pass_shares(80, &want)
                .iter()
                .take(3)
                .copied()
                .collect::<Vec<_>>(),
            [40, 40, 0],
            "the pass split hands the list to the first two buckets"
        );
        let take = db_shares(80, &want);
        assert_eq!(take.iter().sum::<usize>(), 80);
        assert!(
            take.iter().take(80).all(|&n| n == 1) && take[80..].iter().all(|&n| n == 0),
            "one each, as far as the list goes: {:?}",
            &take[..5]
        );

        // Fewer buckets than room: the base is real and the remainder goes
        // round, so a bucket that cannot use its base does not hand the whole
        // spare to bucket 0.
        assert_eq!(db_shares(9, &[40, 40, 40]), [3, 3, 3]);
        assert_eq!(db_shares(9, &[1, 40, 40]), [1, 4, 4]);
        assert_eq!(db_shares(80, &[2, 3, 4]), [2, 3, 4]);
        // Degenerate inputs answer rather than panicking.
        assert_eq!(db_shares(10, &[]), Vec::<usize>::new());
        assert_eq!(db_shares(0, &[5, 5]), [0, 0]);
        assert_eq!(db_shares(10, &[0, 0]), [0, 0]);
    }

    /// **A database is asked for the share it will actually be allowed**, not
    /// for the whole list.
    ///
    /// The early return `7bc6e69` removed was what bounded the work; asking
    /// every database for `limit` meant a flooded one collected and dropped 80
    /// hits so the merge could take 8. The budget is known before the walk.
    #[test]
    fn a_database_is_asked_for_its_share_not_the_whole_list() {
        use super::scan_share;
        assert_eq!(scan_share(80, 10), 8);
        assert_eq!(
            scan_share(80, 3),
            27,
            "rounded up, so the sweep can fill 80"
        );
        // More databases than room: still a real question each.
        assert_eq!(scan_share(80, 200), 1);
        // One database, and none at all.
        assert_eq!(scan_share(80, 1), 80);
        assert_eq!(scan_share(80, 0), 80);
    }

    /// The same arithmetic at other widths, since the buckets are now however
    /// many databases are loaded rather than always three.
    #[test]
    fn the_share_holds_for_any_number_of_buckets() {
        use super::pass_shares;
        assert_eq!(
            pass_shares(10, &[]),
            Vec::<usize>::new(),
            "no divide by zero"
        );
        assert_eq!(pass_shares(10, &[40]), [10]);
        assert_eq!(pass_shares(10, &[40, 40]), [5, 5]);
        // Five databases, one of them flooding: it gets its fifth and no more
        // while any other has something to show.
        assert_eq!(pass_shares(10, &[40, 1, 1, 1, 1]), [6, 1, 1, 1, 1]);
        assert_eq!(pass_shares(3, &[40, 40, 40, 40]), [3, 0, 0, 0]);
    }

    /// **The site the gate is applied at**, not just the predicate. Deleting the
    /// `is_palette_target` filter left the suite green, because both regression
    /// tests called the predicate directly and nothing reached the resolver a
    /// remembered search goes through.
    #[test]
    fn a_remembered_internal_sequence_does_not_resolve_to_a_destination() {
        use super::palette_object;
        let s = fixture();
        let ns = Some("public");
        assert!(
            palette_object(&s, ns, ObjectKind::Sequence, "order_counter").is_some(),
            "a serial's own sequence is an ordinary object and can be remembered"
        );
        assert!(
            palette_object(&s, ns, ObjectKind::Sequence, "orders_id_seq").is_none(),
            "an identity column's counter opens an editor that would refuse"
        );
        assert!(palette_object(&s, ns, ObjectKind::Sequence, "gone").is_none());
    }

    #[test]
    fn an_identity_columns_counter_is_never_a_result() {
        // It matches by name, and is still withheld: its activation would be an
        // editor that refuses to open.
        assert!(!object_names("orders_id_seq").contains(&"orders_id_seq".to_string()));
        assert!(!object_names("seq").contains(&"orders_id_seq".to_string()));
    }

    /// `is_palette_target` is asked on the **history** path as well as the search
    /// path, and this is why: a `serial`'s sequence is an ordinary object and a
    /// legitimate result, so it can be recorded in search history — but migrating
    /// its column to an identity column makes that same sequence internal. The
    /// remembered row must then stop being offered, or Enter opens an editor on a
    /// counter the server won't let anyone alter.
    #[test]
    fn a_sequence_that_becomes_internal_stops_being_a_palette_target() {
        let seq = |internal: bool| {
            schemaic_core::schema::ObjectItem::Sequence(SequenceInfo {
                name: "orders_id_seq".into(),
                schema: Some("public".into()),
                owned_by: Some(SequenceOwner {
                    table: "orders".into(),
                    column: "id".into(),
                    internal,
                }),
                ..Default::default()
            })
        };
        assert!(super::is_palette_target(&seq(false)), "a serial's sequence");
        assert!(
            !super::is_palette_target(&seq(true)),
            "the same sequence once the column is an identity column"
        );
    }

    /// The gate is the object editor's own predicate, not a second spelling of
    /// it — so a kind that becomes non-editable later drops out of the palette
    /// without anyone remembering to update it.
    #[test]
    fn the_palette_gate_is_the_editors_own_predicate() {
        for o in fixture().objects_all(ObjectKind::Sequence) {
            assert_eq!(
                super::is_palette_target(&o),
                crate::object_editor::is_editable_object(&o),
                "{}",
                o.name()
            );
        }
    }

    #[test]
    fn an_object_search_is_case_insensitive_and_matches_a_substring() {
        assert_eq!(object_names("status"), vec!["order_status"]);
        // The caller lower-cases the query; the name may be any case.
        assert_eq!(object_names("mood"), vec!["mood"]);
    }

    #[test]
    fn a_term_matching_nothing_finds_no_object() {
        assert!(object_names("zzz").is_empty());
    }

    /// The invariant this whole change exists to establish: the palette lists
    /// exactly the objects the schema tree's filter keeps — the two surfaces read
    /// the same data through the same `ObjectItem::matches_search`.
    ///
    /// The **two** deliberate divergences are the ones a tree row can be and a
    /// palette row can't: an identity column's counter and a routine whose body
    /// is a link symbol. A tree row is context; a palette row is a destination.
    ///
    /// Over `ObjectKind::ALL`, not a hand-written list — this is a *comparison*
    /// of two surfaces, and a kind missing from the loop asserts nothing about
    /// it while still passing.
    #[test]
    fn the_palette_finds_what_the_schema_tree_filter_keeps() {
        let schema = fixture();
        for q in [
            "order", "status", "o", "mood", "seq", "zzz", "email", "total", "hash",
        ] {
            let mut tree: Vec<String> = Vec::new();
            for kind in ObjectKind::ALL {
                let all = schema.objects_all(kind);
                tree.extend(
                    crate::schema_tree::objects_shown(&all, false, false, q)
                        .into_iter()
                        .filter(|o| super::is_palette_target(o))
                        .map(|o| o.name().to_string()),
                );
            }
            assert_eq!(object_names(q), tree, "the two surfaces disagree on {q:?}");
        }
    }
}

#[cfg(test)]
mod option_filter_tests {
    use super::option_kept;

    fn kept<'a>(rows: &[(&'a str, &'a str)], a: &str, keyed: bool) -> Vec<&'a str> {
        rows.iter()
            .filter(|(v, l)| option_kept(v, l, a, keyed))
            .map(|(_, l)| *l)
            .collect()
    }

    /// **A typed number finds the row it names, not the one whose hidden id
    /// contains it.** Go to statement's values are byte offsets, so the
    /// statement *at offset* 40 came first and Enter jumped to line 5.
    #[test]
    fn an_opaque_value_is_not_matched() {
        let rows = [("40", "5: SELECT 1"), ("390", "40: SELECT 1")];
        assert_eq!(kept(&rows, "40", false), ["40: SELECT 1"]);
    }

    /// **A key still is**, which is what lets `>toggle panel ai` work under a
    /// translated label.
    #[test]
    fn a_keyed_value_is_matched_beside_its_label() {
        let rows = [("ai", "KI-Assistent"), ("schema", "Schema")];
        assert_eq!(kept(&rows, "ai", true), ["KI-Assistent"]);
        assert_eq!(kept(&rows, "ki", true), ["KI-Assistent"]);
    }

    /// An empty argument keeps every row, keyed or not.
    #[test]
    fn an_empty_argument_keeps_everything() {
        let rows = [("1", "prod"), ("12", "db1")];
        assert_eq!(kept(&rows, "", false), ["prod", "db1"]);
    }
}

#[cfg(test)]
mod tests {
    use super::{GearKind, gear_entries, ghost_suffix};
    use crate::i18n::tr;
    use schemaic_core::intel::SqlDialect;

    /// **The transaction prompt reads as the sentence it replaced.** It was a
    /// `format!` around a `1 statement` / `{n} statements` match and is now one
    /// catalogue message with the plural inside, written over several lines of
    /// the `.ftl` — where a stray line break would reach the dialog.
    #[test]
    fn the_transaction_prompt_is_one_sentence_with_its_count() {
        assert_eq!(
            tr!("tx-prompt-body", tab = "Query 2", n = 1),
            "Query 2 has an open transaction with 1 statement in it. You can commit to \
             keep the changes, or rollback to discard them."
        );
        assert_eq!(
            tr!("tx-prompt-body-aborted", tab = "Query 2", n = 3),
            "Query 2 has a transaction that a failed statement aborted, with 3 statements \
             in it. It can only be rolled back, which discards the changes."
        );
    }

    fn gear_kinds(d: SqlDialect, exists: bool, read_only: bool, down: bool) -> Vec<GearKind> {
        gear_entries(d, exists, read_only, down)
            .into_iter()
            .map(|e| e.kind)
            .collect()
    }

    /// **The gear's entries, in order, with the kinds beside them** — the menu
    /// routes on the kind, so an entry whose label and discriminant disagree
    /// would render one thing and do another.
    ///
    /// The gear and the tree's blank space are two homes for the same three
    /// server actions; the sibling got this treatment after an ordering
    /// inversion no test could see, and this menu — which has more gates —
    /// stayed inline.
    #[test]
    fn the_gear_offers_the_panel_actions_then_the_server_ones() {
        for d in [SqlDialect::MySql, SqlDialect::Postgres] {
            let labels: Vec<String> = gear_entries(d, true, false, false)
                .into_iter()
                .map(|e| e.kind.label())
                .collect();
            assert_eq!(
                labels,
                [
                    "Refresh",
                    "Collapse all",
                    "Users and privileges",
                    "Server variables",
                    "Performance",
                    "Create database",
                    "Show table sizes",
                ],
                "{d:?}"
            );
            assert_eq!(
                gear_kinds(d, true, false, false),
                [
                    GearKind::Refresh,
                    GearKind::CollapseAll,
                    GearKind::Users,
                    GearKind::ServerVariables,
                    GearKind::Performance,
                    GearKind::CreateDatabase,
                    GearKind::ShowTableSizes,
                ],
                "{d:?}"
            );
        }
    }

    /// **Absent means "not on this engine"; dimmed means "not here".** SQLite
    /// has no accounts and no `CREATE DATABASE`, so the gear keeps the entries
    /// that need no server, its settings — its PRAGMAs, which it does have —
    /// and its table sizes, which `dbstat` answers, rather than showing two dead
    /// rows a user would hunt for the setting to enable.
    #[test]
    fn the_gear_omits_what_the_engine_has_not_got() {
        assert_eq!(
            gear_kinds(SqlDialect::Sqlite, true, false, false),
            [
                GearKind::Refresh,
                GearKind::CollapseAll,
                GearKind::ServerVariables,
                GearKind::Performance,
                GearKind::ShowTableSizes
            ]
        );
        // And with no saved connection: `edit_ctx` falls back to MySQL, so
        // without this gate a fresh install offered `Create database`, opened
        // the form and previewed real SQL against a connection id naming
        // nothing. Same gate, same reason, as the blank-space menu's.
        assert_eq!(
            gear_kinds(SqlDialect::MySql, false, false, false),
            [
                GearKind::Refresh,
                GearKind::CollapseAll,
                GearKind::ShowTableSizes
            ]
        );
    }

    /// The two dimming rules, which are **different questions**: browsing
    /// accounts writes nothing, so read-only does not touch it; a connection
    /// that cannot be reached dims both, because either would open on a fetch
    /// or an Apply that fails with what the header already says.
    #[test]
    fn the_gear_dims_a_write_on_read_only_and_both_on_a_down_connection() {
        let disabled = |read_only, down| -> Vec<(GearKind, bool)> {
            gear_entries(SqlDialect::MySql, true, read_only, down)
                .into_iter()
                .map(|e| (e.kind, e.disabled))
                .collect()
        };
        let of = |v: &[(GearKind, bool)], k: GearKind| {
            v.iter().find(|(x, _)| *x == k).expect("present").1
        };

        let ro = disabled(true, false);
        assert!(!of(&ro, GearKind::Users), "read-only must not dim a read");
        assert!(!of(&ro, GearKind::ServerVariables), "nor this one");
        assert!(of(&ro, GearKind::CreateDatabase));

        let down = disabled(false, true);
        assert!(of(&down, GearKind::Users));
        assert!(of(&down, GearKind::ServerVariables));
        assert!(of(&down, GearKind::CreateDatabase));

        // Refresh is never dimmed — a down connection is the one most worth
        // re-reading — and neither is anything that needs no server.
        for v in [disabled(true, true), ro, down] {
            assert!(!of(&v, GearKind::Refresh));
            assert!(!of(&v, GearKind::CollapseAll));
            assert!(!of(&v, GearKind::ShowTableSizes));
        }
    }

    /// The panic this function exists to prevent: a Turkish schema with a table
    /// named `İzmir`, and the user types one `i`. Reproduced in
    /// `review/palettecheck/` before the fix.
    #[test]
    fn ghost_suffix_survives_a_name_that_changes_length_when_lowercased() {
        assert_eq!(ghost_suffix("İzmir", "i").as_deref(), Some("zmir"));
        // The other two the finding names, for the same reason.
        assert_eq!(ghost_suffix("ẞtrasse", "ß").as_deref(), Some("trasse"));
        assert_eq!(ghost_suffix("Kelvin", "k").as_deref(), Some("elvin"));
    }

    #[test]
    fn ghost_suffix_is_case_insensitive_and_keeps_the_original_casing() {
        assert_eq!(ghost_suffix("Orders", "ord").as_deref(), Some("ers"));
        assert_eq!(ghost_suffix("Orders", "ORD").as_deref(), Some("ers"));
        assert_eq!(
            ghost_suffix("orderDetails", "order").as_deref(),
            Some("Details")
        );
    }

    #[test]
    fn ghost_suffix_has_nothing_to_show_when_there_is_no_tail() {
        assert_eq!(ghost_suffix("Orders", "orders"), None, "fully typed");
        assert_eq!(ghost_suffix("Orders", "xyz"), None, "not a prefix");
        assert_eq!(ghost_suffix("", ""), None, "nothing to complete");
    }

    #[test]
    fn ghost_suffix_with_an_empty_query_offers_the_whole_completion() {
        assert_eq!(ghost_suffix("Orders", "").as_deref(), Some("Orders"));
    }

    /// Multi-byte names that *don't* change length must still slice correctly.
    #[test]
    fn ghost_suffix_handles_ordinary_multibyte_names() {
        assert_eq!(ghost_suffix("café_log", "caf").as_deref(), Some("é_log"));
        assert_eq!(ghost_suffix("café_log", "café").as_deref(), Some("_log"));
        assert_eq!(
            ghost_suffix("日本語table", "日本").as_deref(),
            Some("語table")
        );
    }
}

#[cfg(test)]
mod row_menu_tests {
    use super::{field_entries, key_entries};
    use schemaic_core::intel::SqlDialect::{MySql, Postgres, Sqlite};
    use schemaic_core::schema::TableShape as Shape;

    /// These two rows open the designer, which every engine now has — SQLite
    /// reaches a retype or a constraint by rebuilding the table. They were once
    /// ungated for the wrong reason (nobody had gated them, so the answer was a
    /// literal `true`) and are gated now on the question they were standing in
    /// for, `ddl::supports_table_design`.
    ///
    /// **What can fail here and what can't.** All three shipping engines answer
    /// yes, so no assertion over these three can fail on a *dialect* today; the
    /// value is in the `is_view` half, which
    /// `a_view_offers_no_column_or_key_entry_on_any_engine` below covers, and in
    /// the claim underneath — that the designer can really express the edit on
    /// every engine — which is tested where it lives, against the emitter:
    /// `core::ddl`'s `table_design_is_offered_exactly_where_a_retype_emits`,
    /// `every_engine_can_express_a_column_retype` and
    /// `sqlite_reaches_a_retype_through_the_rebuild_and_the_others_alter_in_place`.
    #[test]
    fn every_engine_designs_from_a_column_or_a_key_row() {
        for d in [MySql, Postgres, Sqlite] {
            assert!(field_entries(d, Shape::Table).edit, "Edit column {d:?}");
            assert!(key_entries(d, None, Shape::Table).edit, "Edit index {d:?}");
        }
    }

    /// **A view's column row is not a table's.** The tree renders one under a
    /// view exactly as under a table — `is_view` only picks a different glyph —
    /// so an ungated menu offers Edit column and a red Drop for something that
    /// has neither, opens the *table* designer on the view, and lets the refusal
    /// arrive from the server instead of from the menu. Every engine refuses:
    /// MySQL `… is not BASE TABLE`, PostgreSQL in kind, and SQLite's rebuild
    /// route emits `DROP TABLE` on a view.
    #[test]
    fn a_view_offers_no_column_or_key_entry_on_any_engine() {
        for d in [MySql, Postgres, Sqlite] {
            let f = field_entries(d, Shape::View);
            assert!(!f.edit && !f.drop, "{d:?} column on a view: {f:?}");
            for constraint in [None, Some("uq_email")] {
                let k = key_entries(d, constraint, Shape::View);
                assert!(
                    !k.edit && !k.drop_foreign_key && !k.drop_index,
                    "{d:?} key {constraint:?} on a view: {k:?}"
                );
            }
        }
    }

    /// What SQLite *can* do stays. Hiding these would take away drops the
    /// engine performs — it has `ALTER TABLE … DROP COLUMN` and `DROP INDEX`.
    #[test]
    fn sqlite_still_drops_a_column_and_a_plain_index() {
        assert!(field_entries(Sqlite, Shape::Table).drop);
        assert!(key_entries(Sqlite, None, Shape::Table).drop_index);
    }

    /// The two that really do need the twelve-step rebuild.
    #[test]
    fn sqlite_drops_no_constraint() {
        assert!(
            !key_entries(Sqlite, None, Shape::Table).drop_foreign_key,
            "no ALTER TABLE … DROP CONSTRAINT"
        );
        assert!(
            !key_entries(Sqlite, Some("uq_email"), Shape::Table).drop_index,
            "a UNIQUE index is part of the table definition"
        );
    }

    #[test]
    fn the_full_engines_offer_every_row_entry() {
        for d in [MySql, Postgres] {
            let f = field_entries(d, Shape::Table);
            assert!(f.edit && f.drop, "{d:?} column");
            for constraint in [None, Some("uq_email")] {
                let k = key_entries(d, constraint, Shape::Table);
                assert!(
                    k.edit && k.drop_foreign_key && k.drop_index,
                    "{d:?} key {constraint:?}"
                );
            }
        }
    }
}

#[cfg(test)]
mod sqlite_create_menu_tests {
    use super::create_children;
    use schemaic_core::intel::SqlDialect::Sqlite;

    /// The submenu used to be empty on SQLite — there was no emitter to build a
    /// `CREATE TABLE` with, and then none to build a `CREATE VIEW` with either.
    /// Both are there now.
    ///
    /// **No `CREATE TRIGGER` entry, and not for the reason this comment used to
    /// give.** It said "nothing reads a SQLite trigger back", which `2cfcf4f`
    /// made false in the same range — `sqlite_trigger_info` parses one out of
    /// `sqlite_master`, and the trigger *editor* is offered on SQLite (see
    /// `object_menu_tests`). The submenu is a different list: a trigger is
    /// created from the object it hangs off, on every engine, so it has no entry
    /// here on any of them.
    #[test]
    fn sqlite_can_create_a_table_and_a_view() {
        let labels: Vec<String> = create_children(Sqlite, false)
            .into_iter()
            .map(|e| e.kind.label())
            .collect();
        assert_eq!(labels, vec!["Table", "View"]);
    }

    #[test]
    fn a_read_only_sqlite_connection_can_create_nothing() {
        assert!(create_children(Sqlite, true).iter().all(|e| e.disabled));
    }
}

/// **The irreversible entry is last in its group, in every context menu.**
///
/// `8a85fa1`'s whole subject is one menu order — Open · Read · Tree state ·
/// Write (irreversible last, coloured `theme::error`) · AI explain — written out
/// above [`context_menu_overlay`]'s builder. Its commit message records that the
/// six menus had already drifted into six orderings once, and that the key row
/// *"opened straight onto Drop index"*: the row the cursor lands on after a
/// right-click was the one that destroys an index. That is a rule with a
/// production bug history and no test, because the ordering lives inside
/// `build: Rc<dyn Fn(CtxMenu) -> Vec<MenuEntry>>`, a closure over the whole `Ui`
/// bundle, which no unit test can call.
///
/// So this reads the source, like [`crate::widgets`]'s popup-anchor gate and
/// `core/tests/doc_coverage.rs`. **It checks the load-bearing half only** — the
/// half a mistake in is destructive rather than merely untidy — and it can do
/// that precisely because the destructive entries mark themselves: every one is
/// built with `MenuEntry::action_colored(…, theme::error, …)`, which is the same
/// fact the menu shows the user.
///
/// Two things it deliberately does not check, recorded here so the shorter rule
/// isn't mistaken for the whole one. The full skeleton is a *subsequence* claim
/// over five groups, and the shipped code already deviates from it twice,
/// harmlessly: the database arm pushes **Collapse all** after Refresh where the
/// skeleton closes the read group with Refresh, and the table arm's write group
/// is Import → Edit table → Triggers where the skeleton lists
/// Create/Edit/Import/Triggers. Neither misplaces a destructive entry. Catching
/// those needs the extraction the ledger asks for — a pure
/// `menu_skeleton(kind, offers) -> Vec<MenuSlot>` with the closures attached
/// afterwards — which rewrites every arm of a 700-line `match` and is a change to
/// make with the app running.
#[cfg(test)]
pub(crate) mod menu_order_gate {
    use std::path::{Path, PathBuf};

    fn this_file() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("overlays.rs")
    }

    /// **Find-Anywhere's three passes ask one predicate.**
    ///
    /// Passes 1 and 3 hand-spelled `name.to_lowercase().contains(q)` while
    /// pass 2 went through `schema::object_name_matches` — the same function
    /// asking one question three times and answering it two ways. Nothing
    /// failed for it today, which is why a behavioural test is green either
    /// way: the divergence is what a *future* clause on the predicate would
    /// cause, and the palette would then disagree with the schema tree and
    /// with itself.
    ///
    /// So the assertion is on the source, in `source_gate`'s idiom, scoped to
    /// the one function rather than the file — `overlays.rs` has other
    /// lower-casing that is not a search predicate.
    #[test]
    fn find_anywhere_matches_through_the_one_predicate() {
        let src = std::fs::read_to_string(this_file()).expect("this file");
        let body = crate::source_gate::production_code(&src);
        let at = body
            .find("fn schema_hits(")
            .expect("schema_hits is gone — this gate is stale");
        // To the next top-level item, not through `source_gate::item_end`: this
        // function carries a `'cols:` loop label, and that helper's
        // char-or-lifetime skip is not the tool for a body this shape.
        //
        // `schema_hits`, not `find_matches` — the three passes live in the
        // former, and a gate scoped to the latter scans forty lines of
        // delegation and reports success.
        let end = body[at..]
            .find(
                "
fn ",
            )
            .map(|n| at + n)
            .unwrap_or(body.len());
        // Split so this assertion is not itself a match.
        let spelled = format!("to_lowercase().{}(q)", "contains");
        assert!(
            !body[at..end].contains(&spelled),
            "a Find-Anywhere pass spells the search predicate itself; every \
             schema-search surface matches through `schema::object_name_matches` \
             (or a wrapper of it), or the palette drifts from the tree"
        );
    }

    /// **The gear's rows ask their gate live.**
    ///
    /// `GearKind::disabled_when` is pure and `gear_entries` is tested over it,
    /// but neither can see the bug this was: the row builder captured
    /// `e.disabled` into a per-row `bool` at build time, and the menu is
    /// deliberately not rebuilt while it stands, so a connection that dropped
    /// under it left `Create database` and `Users and privileges` lit and
    /// acting. The decision lives inside a `dyn_container` builder, which no
    /// test here can reach — so this asks the source instead, in
    /// `source_gate`'s idiom.
    #[test]
    fn the_gear_menu_does_not_freeze_its_gate() {
        let src = std::fs::read_to_string(this_file()).expect("this file");
        let body = crate::source_gate::production_code(&src);
        // Split so this assertion is not itself a match.
        let frozen = format!("let disabled = e.{}", "disabled;");
        assert!(
            !body.contains(&frozen),
            "the gear's row builder captures its gate; a connection that drops \
             under a standing menu must dim the rows in place"
        );
        assert!(
            body.matches("disabled_when(").count() >= 4,
            "both the style closure and the click handler have to re-ask, and \
             `gear_entries` builds its two gated rows from the same predicate"
        );
    }

    /// **Find-Anywhere's history branch consults `hidden` too.**
    ///
    /// The filtering itself is `search_history::recent_visible`, and its unit
    /// tests are in `core`. What has no unit test is the *composition* —
    /// whether `build_items`' empty-query arm calls that function rather than
    /// the unfiltered `recent`, which is exactly where the bug lived. Only a
    /// running palette can be asked, so this asks the source instead.
    ///
    /// A future third branch that reads `recent` is a fresh instance of the
    /// same bug, which is why the assertion is "this file does not call the
    /// unfiltered one" and not "the arm calls the filtered one".
    #[test]
    fn find_anywhere_never_reads_the_unfiltered_history() {
        let src = std::fs::read_to_string(this_file()).expect("this file");
        let body = crate::source_gate::production_code(&src);
        assert!(
            body.contains("search_history::recent_visible("),
            "the palette's empty-query list must filter hidden databases; a \
             hidden database is gone from Find-Anywhere on both branches"
        );
        // `recent_visible(` contains `recent(`'s name but not its call shape,
        // so the plain spelling is what this looks for.
        assert!(
            !body.contains("search_history::recent(&"),
            "a Find-Anywhere branch reads the history unfiltered by `hidden`"
        );
        assert!(
            !body.contains("search_history::recent(v"),
            "a Find-Anywhere branch reads the history unfiltered by `hidden`"
        );
    }

    /// One entry construction found in the builder.
    #[derive(Debug)]
    struct Built {
        arm: String,
        line: u32,
        label: String,
        destructive: bool,
        /// Whether this entry lands in the menu itself (`entries`) rather than in
        /// a submenu's own vector — the colour swatches are `MenuEntry`s too, and
        /// they are not rows of the menu whose order is under test.
        top_level: bool,
    }

    /// Every `MenuEntry` construction inside the context-menu builder, in source
    /// order, tagged with the `CtxKind` arm it sits in.
    ///
    /// The scan is bounded by the builder's own two landmarks: it starts at the
    /// `let build:` binding and stops at the `AI explain` row, which is pushed
    /// *outside* the `match` and is therefore the fixed tail of every menu — the
    /// one entry that legitimately follows a Drop.
    ///
    /// A constructor's head may wrap over several lines (`rustfmt` breaks the
    /// long ones, and two labels are `if …` expressions rather than literals), so
    /// the label is the first string literal within the following few lines and
    /// `theme::error` is looked for in the same span, before the closure starts.
    /// That is approximate by design: it is an ordering gate, not a parser.
    fn built_entries(src: &str) -> Vec<Built> {
        let lines: Vec<&str> = src.lines().collect();
        // Both landmarks are searched *forward*, and the second from the first:
        // the module comment above the builder quotes "AI explain" too, and
        // taking that one made the range empty and the whole gate vacuous — it
        // passed by finding nothing, which is why the counts below are asserted.
        let find_from = |at: usize, needle: &str| {
            lines
                .iter()
                .skip(at)
                .position(|l| l.contains(needle))
                .map(|i| i + at)
                .unwrap_or_else(|| panic!("the builder's landmark is gone: {needle}"))
        };
        let start = find_from(0, "let build: Rc<dyn Fn(CtxMenu)");
        let end = find_from(start, AI_EXPLAIN);

        let mut out = Vec::new();
        let mut arm = "(before the match)".to_string();
        for i in start..end {
            let t = lines[i].trim_start();
            if let Some(rest) = t.strip_prefix("CtxKind::") {
                arm = rest
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .find(|s| !s.is_empty())
                    .unwrap_or("?")
                    .to_string();
            }
            // The two arms whose write group is a helper's output rather than a
            // constructor here (`create_submenu` builds the Create ▸ entry). The
            // gate has to see it or those arms look as though they stop at the
            // read group.
            if t.starts_with("entries.extend(create_submenu(") {
                out.push(Built {
                    arm: arm.clone(),
                    line: i as u32 + 1,
                    label: CREATE_SUBMENU.to_string(),
                    destructive: false,
                    top_level: true,
                });
                continue;
            }
            // `export_submenu` is the same case as `create_submenu` above: all
            // three arms build their `Export ▸` entry through it, so the
            // constructor is in the helper and not here. Without this the gate
            // stops seeing `Export` in the menu at all — and the skip below,
            // which is what states that its placement is deliberate, becomes a
            // branch that can never run while still reading as live coverage.
            if t.starts_with("entries.push(export_submenu(") {
                out.push(Built {
                    arm: arm.clone(),
                    line: i as u32 + 1,
                    label: EXPORT_SUBMENU.to_string(),
                    destructive: false,
                    top_level: true,
                });
                continue;
            }
            let is_ctor = ["action(", "action_icon(", "action_colored(", "sub("]
                .iter()
                .any(|c| t.contains(&format!("MenuEntry::{c}")));
            if !is_ctor {
                continue;
            }
            // Comments are cut out of the span first: one entry explains its own
            // label with `"(0)" reads as a broken count` two lines above the label
            // itself, and the scan read the comment's string as the entry's name.
            let span = |from: usize, len: usize| -> String {
                lines[from..(from + len).min(lines.len())]
                    .iter()
                    .map(|l| l.split_once("//").map_or(*l, |(code, _)| code))
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            // Twelve lines, and the label is read only from the part *before* the
            // action closure: one entry's label is an `if` whose arms are four
            // comment lines below the constructor, and a window narrow enough to
            // miss it read the entry as nameless. Cutting at `move ||` is what
            // makes the wider window safe — a literal in a closure body is not a
            // label, and mistaking one for a label is how this would pass.
            let head: String = span(i, 12);
            // The AI explain row is pushed *outside* the `match` and is the fixed
            // tail of every menu — the one entry that legitimately follows a
            // Drop. Its constructor sits one line above its label, so bounding
            // the scan by the label alone still catches it.
            if head.contains(AI_EXPLAIN) {
                continue;
            }
            let first_literal = |span: &str| {
                span.split_once('"')
                    .and_then(|(_, r)| r.split_once('"'))
                    .map(|(l, _)| l.to_string())
            };
            let closure_at = head.find("move ||").unwrap_or(head.len());
            let mut label = head[..closure_at]
                .split_once("MenuEntry::")
                .and_then(|(_, r)| first_literal(r))
                .unwrap_or_default();
            // Two entries name themselves through a `let label = if … { "A" }
            // else { "B" }` above the constructor (Favourite/Unfavourite, and the
            // key row's Edit, which is named for what the row *is*). The binding
            // holds every alternative and they all belong to the same group, so
            // the first is enough to place the entry — and leaving the label empty
            // would have silently excused both from the group check below.
            if label.is_empty() {
                label = (i.saturating_sub(12)..i)
                    .rev()
                    .find(|&j| lines[j].contains("let label = "))
                    .and_then(|j| first_literal(&span(j, 6)))
                    .unwrap_or_default();
            }
            // In `entries` itself, or in a submenu's own vector? The statement the
            // constructor belongs to opens at most a line or two above it.
            let top_level = (i.saturating_sub(3)..=i)
                .rev()
                .find_map(|j| {
                    let s = lines[j].trim_start();
                    s.split_once(".push(")
                        .or_else(|| s.split_once(".extend("))
                        .map(|(recv, _)| recv)
                })
                .is_some_and(|recv| recv == "entries");
            out.push(Built {
                arm: arm.clone(),
                line: i as u32 + 1,
                label,
                destructive: head[..closure_at].contains("theme::error"),
                top_level,
            });
        }
        out
    }

    /// The Create ▸ entry, which two arms contribute through `create_submenu`
    /// rather than by constructing it here — named by its message id, as every
    /// entry the scan reads is.
    const CREATE_SUBMENU: &str = "tree-create";

    /// The Export ▸ entry, which `export_submenu` builds for three arms.
    const EXPORT_SUBMENU: &str = "tree-export";

    /// The `AI explain` row's message id **as it appears in the source**, quotes
    /// and all: the fixed tail every menu ends on, and the landmark the scan
    /// stops at. The quotes are what keep a comment that names the row from
    /// standing in for it.
    const AI_EXPLAIN: &str = "\"tree-ai-explain\"";

    /// **The skeleton as data.** Which group of the ordering comment above `build`
    /// each entry belongs to — 1 Open, 2 Read, 3 Tree state, 4 Write — so "every
    /// menu is a subsequence of one skeleton" becomes an assertion instead of a
    /// paragraph. `AI explain` is group 5 and is pushed outside the `match`, so it
    /// never reaches this table.
    ///
    /// An unknown label **fails** the gate rather than being skipped, and that is
    /// the load-bearing half: a thirteenth entry cannot be added to any menu
    /// without placing it in the skeleton first, which is the drift the comment was
    /// written to stop and could not.
    ///
    /// **Keyed on message ids**, not on what the entries say: the builder spells
    /// every label `tr!("tree-…")`, so the first literal the scan reads is the
    /// id — which is also what keeps this table true in every language.
    ///
    /// **One table for every menu.** `schema_tree`'s blank-space menu places
    /// its entries by asking this function, rather than mirroring its numbers.
    pub(crate) fn group(label: &str) -> Option<u8> {
        Some(match label {
            // 1. Open — what a double-click would have done.
            "tree-open-in-cli" | "tree-open" | "tree-open-in-new-tab" => 1,
            // 2. Read — the clipboard, then what the node can show you, closing
            //    with Refresh. `Collapse all` only rearranges the tree under the
            //    row and sits *after* Refresh in the database arm; the skeleton's
            //    wording says the group closes with Refresh, so that is a real
            //    deviation — one this gate tolerates because it stays inside the
            //    group and misplaces nothing irreversible. Recorded, not hidden.
            "tree-copy-name"
            | "tree-copy-qualified-name"
            | "tree-properties"
            // A reading of the loaded schema, writing nothing.
            | "tree-used-by"
            | "tree-live-monitor"
            | "tree-er-diagram"
            // **Group 2, beside the ER diagram, and not the writing group.** A
            // comparison reads two databases and emits nothing: the plan it
            // builds goes to the DDL preview, where Apply lives and where the
            // write guard is. Putting it in group 4 would place a read above
            // `Drop` and misfile the one entry whose whole point is that it
            // changes nothing by itself.
            | "tree-compare-with"
            // One node, two spellings, same slot: a table has four things to
            // generate and gets the submenu, a view has one and keeps the flat
            // entry rather than spending a hover on a lone child.
            | "tree-generate"
            | "tree-generate-ddl"
            // Not a context-menu row today — it is raised from the SCHEMA gear
            // and from the tree's blank space, and `schema_tree`'s own half of
            // this gate asks this table for its number. It is in the table because
            // that is what the table is for: a label with no group fails, so a
            // second menu cannot place an entry this one has never heard of.
            | "tree-users"
            // Raised from the same two places as the browser, for the same
            // reason, and a read of the server like it.
            | "tree-server-variables"
            | "tree-performance"
            | "tree-refresh"
            | "tree-collapse-all" => 2,
            // 3. Tree state — the row, not the object.
            "tree-favourite" | "tree-unfavourite" | "tree-colour" | "tree-hide" => 3,
            // 4. Write, with the irreversible entries last inside it. The order
            //    *within* the group is not checked: the table arm ships
            //    Import → Edit table → Triggers where the skeleton lists
            //    Create/Edit/Import/Triggers, the second recorded deviation.
            //    `drop_is_the_last_entry_before_ai_explain` is what pins the part
            //    of the group order that matters.
            // `Refresh view` is **group 4 and `Refresh` is group 2**, and the
            // near-collision is the point: one reloads the tree, the other
            // rewrites the view's stored rows on the server. A materialized
            // view's menu carries both, and this table is what keeps them on
            // opposite sides of the separator.
            // `Create extension` is the Extensions folder's `Create {}`: the
            // picker rather than the object editor, spelled as a message of
            // its own. `Back up` writes a file, not the server, like `Export`
            // beside it; it sits with the node's round trips for the same
            // reason. `Copy to` writes another database — a `CREATE TABLE`
            // there and its rows — so it is a write, if not of this one.
            CREATE_SUBMENU
            | "tree-create-kind"
            | "tree-folder-create-extension"
            | "tree-import"
            | "tree-back-up"
            | "tree-copy-to"
            | "tree-restore-from-file"
            | "tree-edit-table"
            | "tree-edit-view"
            // An Open data file view's read options: a view edit, opened
            // in the view editor.
            | "tree-csv-read-options"
            | "tree-edit-column"
            | "tree-edit-index"
            | "tree-edit-primary-key"
            | "tree-edit-foreign-key"
            | "tree-edit-kind"
            | "tree-triggers"
            | "tree-refresh-view"
            | "tree-truncate"
            | "tree-drop"
            | "tree-drop-index"
            | "tree-drop-foreign-key"
            // The gear's and the blank space's `Create database` — not a
            // context-menu row, in the table for `tree-users`' reason above.
            | "tree-new-database" => 4,
            _ => return None,
        })
    }

    /// `8a85fa1`'s whole subject: one skeleton, and each menu a subsequence of it,
    /// so the same action is in the same place whatever the row is. The commit
    /// records that the six menus had already drifted into six orderings once —
    /// with the key row opening straight onto `Drop index` — and it added no test.
    ///
    /// The scan is over the source rather than over a built menu because the order
    /// is a property of the *source*: a dialect or a read-only connection can only
    /// omit an entry, never move one, so one pass covers every engine and every
    /// permission state at once. That is also why the ordering was untestable
    /// through `build` — it closes over a `Ui`.
    #[test]
    fn every_menu_is_a_subsequence_of_the_skeleton() {
        let src = std::fs::read_to_string(this_file()).expect("this file");
        let built: Vec<Built> = built_entries(&src)
            .into_iter()
            .filter(|b| b.top_level)
            .collect();

        let mut unplaced: Vec<String> = Vec::new();
        let mut out_of_order: Vec<String> = Vec::new();
        let mut arms: Vec<String> = Vec::new();
        let mut highest: (u8, String) = (0, String::new());
        for b in &built {
            if arms.last() != Some(&b.arm) {
                arms.push(b.arm.clone());
                highest = (0, String::new());
            }
            // **`Export` is deliberately outside the skeleton**, and it is the
            // one label that legitimately sits *inside* the writing group
            // without writing anything. On a database or a namespace it is the
            // middle of `Import → Export ▸ → Create ▸`, the three entries about
            // the node as a whole; on a table it sits directly below `Import`.
            // Both placements pair it with the import it is the round trip of,
            // which is the thing a reader is looking for, and neither can be
            // wrong in the way this gate exists to catch: it writes a *file* and
            // never the server, so it is never the irreversible entry. The
            // position that actually matters is still pinned, by
            // `drop_is_the_last_entry_before_ai_explain`.
            if b.label == EXPORT_SUBMENU {
                continue;
            }
            let Some(g) = group(&b.label) else {
                unplaced.push(format!("{}: `{}` at line {}", b.arm, b.label, b.line));
                continue;
            };
            if g < highest.0 {
                out_of_order.push(format!(
                    "{}: `{}` (group {g}) at line {} comes after `{}` (group {}) — \
                     the menu is no longer a subsequence of the skeleton",
                    b.arm, b.label, b.line, highest.1, highest.0
                ));
            } else {
                highest = (g, b.label.clone());
            }
        }
        assert!(
            unplaced.is_empty(),
            "entries with no place in the skeleton — add them to `group`, in the \
             group they belong to:\n{}",
            unplaced.join("\n")
        );
        assert!(out_of_order.is_empty(), "{}", out_of_order.join("\n"));

        // And the scan is still finding the menus, or it passes by seeing nothing.
        //
        // **This counts arms of the builder it already reads**, so it can say
        // the scan has not gone blind *inside this file* and nothing more. A
        // top-level menu built elsewhere is outside the gate entirely —
        // `this_file()` hard-codes `src/overlays.rs` — and one already was:
        // `schema_tree::blank_space_entries`, which shipped inverting groups 4
        // and 2. Its own half of this gate is
        // `schema_tree::tests::blank_space_is_a_subsequence_of_the_skeleton`,
        // and a third source needs the same, because this number will not
        // notice it either.
        assert_eq!(
            arms.len(),
            7,
            "seven `CtxKind` arms are expected, found {arms:?}"
        );
        assert!(
            built.len() >= 35,
            "only {} rows found across the seven menus — has the builder moved?",
            built.len()
        );
    }

    /// The gate must **see** `Export`, not merely be willing to skip it.
    ///
    /// It is built by `export_submenu` rather than by a constructor in the
    /// builder, so `built_entries` needs its own branch for the call — exactly as
    /// it has one for `create_submenu`. Without that branch the scan finds no
    /// `Export` at all: the skip in
    /// `every_menu_is_a_subsequence_of_the_skeleton` never runs, its comment
    /// about the entry's deliberate placement describes nothing, and the day
    /// someone gives `Export` a group in the skeleton the gate has no entry to
    /// check it against. This is the seam — a helper's output and the scanner
    /// that has to recognise it — and it is the one a test written against the
    /// scanner alone would miss.
    #[test]
    fn the_scan_sees_the_export_submenu_in_all_three_arms() {
        let src = std::fs::read_to_string(this_file()).expect("this file");
        let arms: Vec<String> = built_entries(&src)
            .into_iter()
            .filter(|b| b.top_level && b.label == EXPORT_SUBMENU)
            .map(|b| b.arm)
            .collect();
        assert_eq!(
            arms,
            vec!["Database", "Schema", "Table"],
            "the three nodes that offer Export are the three the scan should find it in"
        );
    }

    /// The one position in the skeleton that is not a matter of taste: the row the
    /// cursor lands on after a right-click must never be the irreversible one, so
    /// every Drop is the **last** entry its own menu contributes, and the only
    /// thing that follows it is the `AI explain` row pushed outside the `match`.
    #[test]
    fn drop_is_the_last_entry_before_ai_explain() {
        let src = std::fs::read_to_string(this_file()).expect("this file");
        let built: Vec<Built> = built_entries(&src)
            .into_iter()
            .filter(|b| b.top_level)
            .collect();

        let mut arms: Vec<String> = Vec::new();
        for b in &built {
            if !arms.contains(&b.arm) {
                arms.push(b.arm.clone());
            }
        }
        let mut dropless: Vec<&str> = Vec::new();
        for arm in &arms {
            let rows: Vec<&Built> = built.iter().filter(|b| &b.arm == arm).collect();
            let drops: Vec<&&Built> = rows
                .iter()
                .filter(|b| b.label.starts_with("tree-drop"))
                .collect();
            if drops.is_empty() {
                dropless.push(arm);
                continue;
            }
            let last = rows.last().expect("a non-empty arm");
            assert!(
                last.label.starts_with("tree-drop"),
                "{arm}: the menu ends on `{}` at line {}, after the irreversible \
                 `{}` at line {}",
                last.label,
                last.line,
                drops.last().expect("a drop").label,
                drops.last().expect("a drop").line
            );
        }
        // **Only the folder has nothing to drop.** A `Types`/`Sequences` folder
        // is structural — it stands for a *set*, not for an object the server
        // holds — so there is nothing there to drop that dropping each member
        // would not do. The database and namespace rows used to be in this list
        // beside it for a quite different reason (the statement had no emitter),
        // and both now end on their own Drop like every other writing menu.
        assert_eq!(
            dropless,
            vec!["ObjectGroup"],
            "which menus carry a Drop has changed"
        );

        // Nothing but `AI explain` follows the `match` — the tail every menu
        // shares, and the reason a Drop being last in its arm is a Drop being last
        // in the menu.
        let lines: Vec<&str> = src.lines().collect();
        let build_at = lines
            .iter()
            .position(|l| l.contains("let build: Rc<dyn Fn(CtxMenu)"))
            .expect("the builder");
        let ai_at = (build_at..lines.len())
            .find(|&i| lines[i].contains(AI_EXPLAIN))
            .expect("the AI explain row");
        let close_at = (ai_at..lines.len())
            .find(|&i| lines[i].trim() == "});")
            .expect("the builder's close");
        let after: Vec<String> = (ai_at + 1..close_at)
            .filter(|&i| lines[i].contains("MenuEntry::"))
            .map(|i| format!("line {}: {}", i + 1, lines[i].trim()))
            .collect();
        assert!(
            after.is_empty(),
            "an entry was added after `AI explain`, which every menu ends on:\n{}",
            after.join("\n")
        );
    }

    #[test]
    fn nothing_follows_an_irreversible_entry_in_its_own_menu() {
        let src = std::fs::read_to_string(this_file()).expect("this file");
        let built = built_entries(&src);

        let mut offenders: Vec<String> = Vec::new();
        let mut seen: Option<(String, u32, String)> = None;
        let mut current_arm = String::new();
        for b in &built {
            if b.arm != current_arm {
                current_arm.clone_from(&b.arm);
                seen = None;
            }
            if b.destructive {
                // A second irreversible entry beside the first is the ordinary
                // shape — Truncate then Drop.
                seen = Some((b.arm.clone(), b.line, b.label.clone()));
            } else if let Some((arm, at, first)) = &seen {
                offenders.push(format!(
                    "{arm}: `{}` at line {} comes after the irreversible `{first}` \
                     at line {at} — a right-click would land the cursor on the \
                     entry that can't be taken back",
                    b.label, b.line
                ));
            }
        }
        assert!(offenders.is_empty(), "{}", offenders.join("\n"));

        // The scan has to still be finding the menus, or it passes by seeing
        // nothing: six irreversible entries across the seven arms.
        let marked: Vec<(&str, &str)> = built
            .iter()
            .filter(|b| b.destructive)
            .map(|b| (b.arm.as_str(), b.label.as_str()))
            .collect();
        assert_eq!(
            marked.len(),
            8,
            "has the builder or the `theme::error` marking changed? {marked:?}"
        );
        assert!(
            built.len() > 40,
            "only {} entries found — has the builder moved?",
            built.len()
        );
    }

    /// The entries that mark themselves destructive are the ones that really
    /// are: using that colour for anything else here would make the gate above
    /// silently weaker, since it keys on exactly that.
    #[test]
    fn the_error_colour_marks_the_drops_and_truncate_and_nothing_else() {
        let src = std::fs::read_to_string(this_file()).expect("this file");
        let mut labels: Vec<String> = built_entries(&src)
            .into_iter()
            .filter(|b| b.destructive)
            .map(|b| b.label)
            .collect();
        labels.sort();
        labels.dedup();
        assert_eq!(
            labels,
            vec![
                "tree-drop",
                "tree-drop-foreign-key",
                "tree-drop-index",
                "tree-truncate"
            ],
            "an entry gained or lost the irreversible marking"
        );
    }
}

#[cfg(test)]
mod menu_open_point_tests {
    use super::menu_open_point;

    /// A closed channel holds no point — which is what makes the next opening
    /// sample afresh rather than inheriting the last gesture's.
    #[test]
    fn a_closed_menu_holds_no_point() {
        assert_eq!(
            menu_open_point(false, Some((10.0, 20.0)), || panic!()),
            None
        );
        assert_eq!(menu_open_point(false, None, || panic!()), None);
    }

    /// Opening samples the pointer once.
    #[test]
    fn opening_samples_the_pointer() {
        assert_eq!(
            menu_open_point(true, None, || (1350.0, 400.0)),
            Some((1350.0, 400.0))
        );
    }

    /// **The bug.** The menu is open and the pointer has moved onto an entry;
    /// the placement closure re-runs because it tracks `window_size()`. It must
    /// re-clamp against the new window from the point it opened at, not jump so
    /// its corner sits under the pointer.
    #[test]
    fn a_standing_menu_keeps_the_point_it_opened_at() {
        let opened = menu_open_point(true, None, || (1350.0, 400.0));
        let after_the_pointer_moved =
            menu_open_point(true, opened, || panic!("the pointer was read again"));
        assert_eq!(after_the_pointer_moved, opened);
    }

    /// And a menu re-opened somewhere else takes the new gesture's point, which
    /// is what the closed run in between is for.
    #[test]
    fn the_next_opening_samples_again() {
        let first = menu_open_point(true, None, || (1350.0, 400.0));
        let closed = menu_open_point(false, first, || panic!());
        let second = menu_open_point(true, closed, || (200.0, 90.0));
        assert_eq!(second, Some((200.0, 90.0)));
    }
}
