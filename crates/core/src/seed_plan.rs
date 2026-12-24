//! The seed plan: what importing a roadmap seed would change in a live hub, computed without touching it (ADR-0019 in
//! the platform workspace). The plan is pure: the store reads the live rows and the last imported values, this module
//! compares them with the seed, classifies each change, marks the console edits an import would replace, projects the
//! public roadmap before and after, and digests the lot so an apply can prove it applies exactly what was reviewed.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

use crate::seed::SeedFile;

/// The kind of roadmap row a change is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A roadmap phase.
    Phase,
    /// A roadmap item.
    Item,
    /// An operator task (never public).
    Task,
}

impl Kind {
    /// Every kind, in the order a plan lists them (parents first).
    pub const ALL: [Kind; 3] = [Kind::Phase, Kind::Item, Kind::Task];

    /// The kind as the audit log names its entity type.
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Phase => "phase",
            Kind::Item => "item",
            Kind::Task => "task",
        }
    }
}

/// How much a change matters, lowest first; a plan's class is its highest change's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum Class {
    /// Internal only: tasks, internal wording and dates, or rows hidden before and after.
    C0,
    /// Public progress on a row visible before and after: status, order, the public due date, a phase's window.
    C1,
    /// Public wording on a row visible before and after: a public name, title or description.
    C2,
    /// Exposure: a row appears or disappears for an audience, or a visible item moves to another phase.
    C3,
}

impl Class {
    /// A short description for the plan's header.
    pub fn describe(self) -> &'static str {
        match self {
            Class::C0 => "internal only",
            Class::C1 => "public progress",
            Class::C2 => "public wording",
            Class::C3 => "exposure",
        }
    }
}

/// One row's file-owned fields by name, as JSON values: timestamps in the hub's wire form, relations as sorted lists.
pub type Fields = BTreeMap<String, Value>;

/// A roadmap as the plan compares it: every row's file-owned fields, by kind and key.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Roadmap {
    /// Phases by key.
    pub phases: BTreeMap<String, Fields>,
    /// Items by key.
    pub items: BTreeMap<String, Fields>,
    /// Tasks by key.
    pub tasks: BTreeMap<String, Fields>,
}

impl Roadmap {
    /// The rows of one kind.
    pub fn rows(&self, kind: Kind) -> &BTreeMap<String, Fields> {
        match kind {
            Kind::Phase => &self.phases,
            Kind::Item => &self.items,
            Kind::Task => &self.tasks,
        }
    }

    /// The rows of one kind, to add to.
    pub fn rows_mut(&mut self, kind: Kind) -> &mut BTreeMap<String, Fields> {
        match kind {
            Kind::Phase => &mut self.phases,
            Kind::Item => &mut self.items,
            Kind::Task => &mut self.tasks,
        }
    }

    /// Whether the roadmap holds no row at all (a hub before its first import).
    pub fn is_empty(&self) -> bool {
        self.phases.is_empty() && self.items.is_empty() && self.tasks.is_empty()
    }
}

/// An optional instant as a JSON value in the hub's wire form (`null` when absent).
fn instant(d: Option<OffsetDateTime>) -> Value {
    d.map_or(Value::Null, |d| Value::String(crate::ts::format(&d)))
}

/// A phase's file-owned fields, as the store reads them and the seed sets them.
#[derive(Debug, Clone)]
pub struct PhaseRow {
    /// Its position in the roadmap.
    pub sort_order: i32,
    /// The name the operator sees.
    pub internal_name: String,
    /// The description the operator sees.
    pub internal_description: String,
    /// The public name.
    pub public_name: String,
    /// The public description.
    pub public_description: String,
    /// When the phase starts.
    pub window_start: Option<OffsetDateTime>,
    /// When the phase ends.
    pub window_end: Option<OffsetDateTime>,
    /// Whether people see it.
    pub visible_human: bool,
    /// Whether bots see it.
    pub visible_bot: bool,
}

impl PhaseRow {
    /// The row as the plan compares it.
    pub fn fields(&self) -> Fields {
        let v = json!({
            "sort_order": self.sort_order, "internal_name": self.internal_name,
            "internal_description": self.internal_description, "public_name": self.public_name,
            "public_description": self.public_description, "window_start": instant(self.window_start),
            "window_end": instant(self.window_end), "visible_human": self.visible_human, "visible_bot": self.visible_bot,
        });
        object(v)
    }
}

/// An item's file-owned fields.
#[derive(Debug, Clone)]
pub struct ItemRow {
    /// The key of its phase.
    pub phase: String,
    /// What kind of item it is.
    pub item_type: String,
    /// The title the operator sees.
    pub internal_title: String,
    /// The description the operator sees.
    pub internal_description: String,
    /// The public title.
    pub public_title: Option<String>,
    /// The public description.
    pub public_description: Option<String>,
    /// Whether people see it (when its phase is visible too).
    pub visible_human: bool,
    /// Whether bots see it (when its phase is visible too).
    pub visible_bot: bool,
    /// Where it stands.
    pub status: String,
    /// When it is planned to start.
    pub planned_at: Option<OffsetDateTime>,
    /// When it is due (internal).
    pub due_at: Option<OffsetDateTime>,
    /// The due date the public roadmap shows.
    pub public_due_at: Option<OffsetDateTime>,
    /// Its position within the phase.
    pub sort_order: i32,
}

impl ItemRow {
    /// The row as the plan compares it.
    pub fn fields(&self) -> Fields {
        let v = json!({
            "phase": self.phase, "item_type": self.item_type, "internal_title": self.internal_title,
            "internal_description": self.internal_description, "public_title": self.public_title,
            "public_description": self.public_description, "visible_human": self.visible_human,
            "visible_bot": self.visible_bot, "status": self.status, "planned_at": instant(self.planned_at),
            "due_at": instant(self.due_at), "public_due_at": instant(self.public_due_at), "sort_order": self.sort_order,
        });
        object(v)
    }
}

/// A task's file-owned fields, its dependencies and platforms included.
#[derive(Debug, Clone)]
pub struct TaskRow {
    /// The key of its item, if any.
    pub item: Option<String>,
    /// What kind of task it is.
    pub task_type: String,
    /// Its title.
    pub title: String,
    /// Its description.
    pub description: String,
    /// Where it stands.
    pub status: String,
    /// When it is scheduled.
    pub scheduled_at: Option<OffsetDateTime>,
    /// Days between reviews of a recurring task.
    pub review_interval_days: Option<i32>,
    /// Whether it waits for the legal entity.
    pub entity_gated: bool,
    /// The keys of the tasks it depends on.
    pub depends_on: BTreeSet<String>,
    /// Its platforms: a platform code, with a target name when one is linked.
    pub platforms: BTreeSet<(String, Option<String>)>,
}

impl TaskRow {
    /// The row as the plan compares it.
    pub fn fields(&self) -> Fields {
        let v = json!({
            "item": self.item, "task_type": self.task_type, "title": self.title, "description": self.description,
            "status": self.status, "scheduled_at": instant(self.scheduled_at),
            "review_interval_days": self.review_interval_days, "entity_gated": self.entity_gated,
            "depends_on": self.depends_on, "platforms": self.platforms,
        });
        object(v)
    }
}

/// The map inside a JSON object built by `json!` (always an object here).
fn object(v: Value) -> Fields {
    match v {
        Value::Object(m) => m.into_iter().collect(),
        // `json!({..})` always builds an object; an empty map keeps the signature total.
        _ => Fields::new(),
    }
}

/// What the plan knows of a row's last import, to tell a console edit from a seed change.
#[derive(Debug, Clone, PartialEq)]
pub enum Base {
    /// The fields the last import wrote (its per-row audit entry).
    Imported(Fields),
    /// No per-row import record (rows imported before per-row records existed, or created in the console);
    /// `edited` says whether the console changed the row after the last import.
    Unknown {
        /// Whether a console action touched the row after the last import.
        edited: bool,
    },
}

/// What the plan knows of each live row's last import, by kind and key; a row missing here is treated as unedited.
pub type Bases = BTreeMap<(Kind, String), Base>;

/// One field a change sets.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FieldChange {
    /// The field's name.
    pub field: String,
    /// The live value (`null` for a new row).
    pub before: Value,
    /// The value the import writes.
    pub after: Value,
    /// Whether the import would replace a console edit of this field.
    pub conflict: bool,
}

/// One row the import would insert or update.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Change {
    /// The kind of row.
    pub kind: Kind,
    /// Its key.
    pub key: String,
    /// Whether the row is new.
    pub insert: bool,
    /// How much the change matters.
    pub class: Class,
    /// The fields it sets, by name.
    pub fields: Vec<FieldChange>,
}

/// One difference on the public roadmap, for one audience.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PublicChange {
    /// `people` or `bots`.
    pub audience: &'static str,
    /// A phase or an item.
    pub kind: Kind,
    /// The row's key.
    pub key: String,
    /// `appears`, `disappears` or `changes`.
    pub what: &'static str,
    /// The public fields that differ (for `changes`), or the row's public fields (for `appears`).
    pub fields: Vec<FieldChange>,
}

/// A row that exists only in the live hub: the import keeps it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LiveOnly {
    /// The kind of row.
    pub kind: Kind,
    /// Its key.
    pub key: String,
}

/// What importing a seed would do.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Plan {
    /// The SHA-256 of the seed file's bytes.
    pub seed_sha256: String,
    /// The highest class of any change, raised to at least C2 when a console edit would be replaced.
    pub class: Class,
    /// How many fields would replace a console edit.
    pub conflicts: usize,
    /// The public roadmap's differences, people first.
    pub public: Vec<PublicChange>,
    /// Every row the import would write.
    pub changes: Vec<Change>,
    /// Rows that exist only in the hub (kept by the import).
    pub live_only: Vec<LiveOnly>,
    /// Target names a task names that no live target on its platforms has (`task: name`; not linked).
    pub unmatched_targets: Vec<String>,
    /// The digest that binds an apply to this plan (lowercase hex).
    pub digest: String,
}

impl Plan {
    /// The short code a maintainer's approval names: the digest's first eight characters.
    pub fn code(&self) -> &str {
        self.digest.get(..8).unwrap_or(&self.digest)
    }

    /// Whether the import would write nothing.
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }
}

/// A plan that cannot be made.
#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    /// A row has no canonical JSON form (it cannot happen with these fields; reported rather than hidden).
    #[error("a roadmap row has no canonical form: {0}")]
    NotCanonical(#[from] crate::snapshot::SnapshotError),
}

/// The fields of each kind that the public roadmap shows (besides visibility).
fn public_fields(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::Phase => &["public_name", "public_description", "window_start", "window_end", "sort_order"],
        Kind::Item => &["phase", "public_title", "public_description", "status", "public_due_at", "sort_order"],
        Kind::Task => &[],
    }
}

/// Public wording fields: a change to one on a visible row is C2.
const WORDING: [&str; 3] = ["public_name", "public_title", "public_description"];
/// Public progress fields: a change to one on a visible row is C1.
const PROGRESS: [&str; 5] = ["status", "sort_order", "public_due_at", "window_start", "window_end"];
/// The two audiences, as the plan names them, with the flag that admits each.
const AUDIENCES: [(&str, &str); 2] = [("people", "visible_human"), ("bots", "visible_bot")];

/// Whether a flag is set in a row (absent counts as unset).
fn flag(f: &Fields, name: &str) -> bool {
    f.get(name).and_then(Value::as_bool).unwrap_or(false)
}

/// The audiences a row is visible to in a roadmap: a phase by its flags, an item by its flags and its phase's,
/// a task never (the same rule as the `public_v1_phases` and `public_v1_items` views).
pub fn audiences(r: &Roadmap, kind: Kind, key: &str) -> BTreeSet<&'static str> {
    let mut out = BTreeSet::new();
    let Some(row) = r.rows(kind).get(key) else { return out };
    for (name, field) in AUDIENCES {
        let visible = match kind {
            Kind::Phase => flag(row, field),
            Kind::Item => {
                let phase = row.get("phase").and_then(Value::as_str).and_then(|p| r.phases.get(p));
                flag(row, field) && phase.is_some_and(|p| flag(p, field))
            }
            Kind::Task => false,
        };
        if visible {
            out.insert(name);
        }
    }
    out
}

/// The roadmap a seed asks for. `targets` lists each platform code's live target names; a target a task names is
/// linked through the first of the task's platforms that has it, and the names no platform has are returned.
pub fn desired(seed: &SeedFile, targets: &BTreeMap<String, BTreeSet<String>>) -> (Roadmap, Vec<String>) {
    let mut r = Roadmap::default();
    for p in &seed.phases {
        let row = PhaseRow {
            sort_order: p.order,
            internal_name: p.internal_name.clone(),
            internal_description: p.internal_description.clone(),
            public_name: p.public_name.clone(),
            public_description: p.public_description.clone(),
            window_start: p.window_start,
            window_end: p.window_end,
            visible_human: p.visible_human,
            visible_bot: p.visible_bot,
        };
        r.phases.insert(p.key.clone(), row.fields());
    }
    // A phase's items are numbered in the order of the file, as the import numbers them.
    let mut positions: BTreeMap<&str, i32> = BTreeMap::new();
    for i in &seed.items {
        let position = positions.entry(i.phase.as_str()).or_insert(0);
        *position += 1;
        let row = ItemRow {
            phase: i.phase.clone(),
            item_type: i.item_type.as_str().to_owned(),
            internal_title: i.internal_title.clone(),
            internal_description: i.internal_description.clone(),
            public_title: i.public_title.clone(),
            public_description: i.public_description.clone(),
            visible_human: i.visible_human,
            visible_bot: i.visible_bot,
            status: i.status.as_str().to_owned(),
            planned_at: i.planned_at,
            due_at: i.due_at,
            public_due_at: i.public_due_at,
            sort_order: *position,
        };
        r.items.insert(i.key.clone(), row.fields());
    }
    let mut unmatched = Vec::new();
    for t in &seed.tasks {
        // A platform code alone, then each named target on the first of the task's platforms that has it.
        let mut platforms: BTreeSet<(String, Option<String>)> = t.platforms.iter().map(|c| (c.clone(), None)).collect();
        for name in &t.targets {
            match t.platforms.iter().find(|c| targets.get(*c).is_some_and(|names| names.contains(name))) {
                Some(code) => {
                    platforms.insert((code.clone(), Some(name.clone())));
                }
                None => unmatched.push(format!("{}: {name}", t.key)),
            }
        }
        let row = TaskRow {
            item: t.item.clone(),
            task_type: t.task_type.as_str().to_owned(),
            title: t.title.clone(),
            description: t.description.clone(),
            status: t.status.as_str().to_owned(),
            scheduled_at: t.scheduled_at,
            review_interval_days: t.review_interval_days,
            entity_gated: t.entity_gated,
            depends_on: t.depends_on.iter().cloned().collect(),
            platforms,
        };
        r.tasks.insert(t.key.clone(), row.fields());
    }
    (r, unmatched)
}

/// The class of one row's change, from what it sets and where the row is visible before and after.
fn classify(kind: Kind, changed: &BTreeSet<&str>, before: &BTreeSet<&str>, after: &BTreeSet<&str>) -> Class {
    if before != after {
        // A row appears or disappears for an audience (a new visible row included).
        return Class::C3;
    }
    if after.is_empty() {
        // Hidden before and after: nothing public changes.
        return Class::C0;
    }
    if kind == Kind::Item && changed.contains("phase") {
        // A visible item moved to another phase changes where the public sees it.
        return Class::C3;
    }
    if changed.iter().any(|f| WORDING.contains(f)) {
        return Class::C2;
    }
    if changed.iter().any(|f| PROGRESS.contains(f)) {
        return Class::C1;
    }
    Class::C0
}

/// Whether the import would replace a console edit of `field`: the live value differs from what the last import
/// wrote, or, without a per-row record, the console touched the row after the last import.
fn is_conflict(base: Option<&Base>, field: &str, live: &Value) -> bool {
    match base {
        Some(Base::Imported(b)) => b.get(field).unwrap_or(&Value::Null) != live,
        Some(Base::Unknown { edited }) => *edited,
        None => false,
    }
}

/// The public fields of a row (for an `appears` entry).
fn public_snapshot(kind: Kind, row: &Fields) -> Vec<FieldChange> {
    public_fields(kind)
        .iter()
        .map(|f| FieldChange {
            field: (*f).to_owned(),
            before: Value::Null,
            after: row.get(*f).cloned().unwrap_or(Value::Null),
            conflict: false,
        })
        .collect()
}

/// The public roadmap's differences between `live` and `want`, people first, then bots; phases before items.
fn public_diff(live: &Roadmap, want: &Roadmap) -> Vec<PublicChange> {
    let mut out = Vec::new();
    for (audience, _) in AUDIENCES {
        for kind in [Kind::Phase, Kind::Item] {
            let keys: BTreeSet<&String> = live.rows(kind).keys().chain(want.rows(kind).keys()).collect();
            for key in keys {
                let was = audiences(live, kind, key).contains(audience);
                let is = audiences(want, kind, key).contains(audience);
                let (what, fields) = match (was, is) {
                    (false, false) => continue,
                    (false, true) => ("appears", public_snapshot(kind, &want.rows(kind)[key])),
                    (true, false) => ("disappears", Vec::new()),
                    (true, true) => {
                        let (a, b) = (&live.rows(kind)[key], &want.rows(kind)[key]);
                        let diff: Vec<FieldChange> = public_fields(kind)
                            .iter()
                            .filter(|f| a.get(**f) != b.get(**f))
                            .map(|f| FieldChange {
                                field: (*f).to_owned(),
                                before: a.get(*f).cloned().unwrap_or(Value::Null),
                                after: b.get(*f).cloned().unwrap_or(Value::Null),
                                conflict: false,
                            })
                            .collect();
                        if diff.is_empty() {
                            continue;
                        }
                        ("changes", diff)
                    }
                };
                out.push(PublicChange { audience, kind, key: key.clone(), what, fields });
            }
        }
    }
    out
}

/// The roadmap after the import: the live rows with the seed's rows written over them (the import never deletes).
fn merged(live: &Roadmap, want: &Roadmap) -> Roadmap {
    let mut out = live.clone();
    for kind in Kind::ALL {
        for (k, f) in want.rows(kind) {
            out.rows_mut(kind).insert(k.clone(), f.clone());
        }
    }
    out
}

/// The plan for importing `seed` (whose bytes hash to `seed_sha256`) into a hub holding `live`, with `targets` the live
/// target names by platform code and `bases` what each live row's last import wrote. The digest covers the seed, every
/// live row and every change, so a plan made against another state never has the same digest.
pub fn plan(
    seed: &SeedFile,
    seed_sha256: &str,
    live: &Roadmap,
    targets: &BTreeMap<String, BTreeSet<String>>,
    bases: &Bases,
) -> Result<Plan, PlanError> {
    // The rows as the seed wants them, and the roadmap as it will be after the import (live rows the seed does not
    // name are kept), so audiences are judged on the whole result, not on the seed alone.
    let (want, unmatched_targets) = desired(seed, targets);
    let after = merged(live, &want);
    let mut changes = Vec::new();
    for kind in Kind::ALL {
        for (key, w) in want.rows(kind) {
            let current = live.rows(kind).get(key);
            let base = bases.get(&(kind, key.clone()));
            let mut fields = Vec::new();
            for (name, value) in w {
                let before = current.and_then(|c| c.get(name)).cloned().unwrap_or(Value::Null);
                // An existing row's unchanged field is not a change; a new row lists every field (before = none).
                if current.is_some() && &before == value {
                    continue;
                }
                let conflict = current.is_some() && is_conflict(base, name, &before);
                fields.push(FieldChange { field: name.clone(), before, after: value.clone(), conflict });
            }
            // A row whose every field agrees is absent from the plan, so the import never touches it.
            if fields.is_empty() {
                continue;
            }
            let changed: BTreeSet<&str> = fields.iter().map(|f| f.field.as_str()).collect();
            let class = classify(kind, &changed, &audiences(live, kind, key), &audiences(&after, kind, key));
            changes.push(Change { kind, key: key.clone(), insert: current.is_none(), class, fields });
        }
    }
    // Conflicts are counted per field: the override must name this exact count (D214 OQ3).
    let conflicts = changes.iter().flat_map(|c| &c.fields).filter(|f| f.conflict).count();
    // The plan's class is its most exposing change.
    let mut class = changes.iter().map(|c| c.class).max().unwrap_or(Class::C0);
    if conflicts > 0 {
        // Replacing a console edit is never a small change (D214, OQ3).
        class = class.max(Class::C2);
    }
    // Rows the seed does not name are kept, never deleted, and listed so git can catch up with the console.
    let live_only = Kind::ALL
        .iter()
        .flat_map(|k| {
            live.rows(*k)
                .keys()
                .filter(|key| !want.rows(*k).contains_key(*key))
                .map(|key| LiveOnly { kind: *k, key: key.clone() })
        })
        .collect();
    // The public projection first in the output, then the digest over everything the reviewer saw.
    let public = public_diff(live, &after);
    let digest = digest(seed_sha256, live, &changes)?;
    Ok(Plan {
        seed_sha256: seed_sha256.to_owned(),
        class,
        conflicts,
        public,
        changes,
        live_only,
        unmatched_targets,
        digest,
    })
}

/// The plan's digest: SHA-256 over a version line, the seed's hash, each live row and each change, every part in
/// canonical JSON (sorted keys, no whitespace) on its own line, rows in kind-then-key order.
fn digest(seed_sha256: &str, live: &Roadmap, changes: &[Change]) -> Result<String, PlanError> {
    let mut h = Sha256::new();
    // A version line, so a later format can never produce a digest equal to this one's.
    h.update(b"content-hub.seed-plan.v1\n");
    h.update(seed_sha256.as_bytes());
    h.update(b"\n");
    for kind in Kind::ALL {
        for (key, fields) in live.rows(kind) {
            h.update(crate::snapshot::canonical(&json!({ "kind": kind, "key": key, "fields": fields }))?);
            h.update(b"\n");
        }
    }
    // A separator, so a row can never be read as a change.
    h.update(b"--\n");
    for c in changes {
        h.update(crate::snapshot::canonical(&serde_json::to_value(c).unwrap_or(Value::Null))?);
        h.update(b"\n");
    }
    Ok(hex(&h.finalize()))
}

/// Bytes as lowercase hexadecimal.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        // Writing to a String cannot fail.
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// The SHA-256 of a seed file's bytes, in lowercase hexadecimal: the `seed_sha256` a plan and an import name.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// A value as the plan prints it: text quoted, `null` as "(none)", anything else as JSON.
fn show(v: &Value) -> String {
    match v {
        Value::Null => "(none)".to_owned(),
        Value::String(s) => format!("{s:?}"),
        other => other.to_string(),
    }
}

/// The plan as a person reads it: the header, the public roadmap's changes first, then every row, the conflicts, the
/// rows the hub alone holds and how to apply it.
pub fn render(p: &Plan) -> String {
    let mut s = String::new();
    // Writing to a String cannot fail, so the results are ignored throughout.
    let _ = writeln!(
        s,
        "seed plan {} — class {:?} ({}); {} row(s) change, {} conflict(s); seed sha256 {}",
        p.code(),
        p.class,
        p.class.describe(),
        p.changes.len(),
        p.conflicts,
        p.seed_sha256
    );
    // The re-plan after an apply must print this line: it is the proof that the import did exactly what was reviewed.
    if p.is_empty() {
        let _ = writeln!(s, "\nNothing to import: the hub already holds this seed.");
    }
    // Public changes come first because they are what the word to apply is really about; internal fields follow.
    for (audience, _) in AUDIENCES {
        let rows: Vec<&PublicChange> = p.public.iter().filter(|c| c.audience == audience).collect();
        let _ = writeln!(s, "\nPublic roadmap for {audience}: {}", if rows.is_empty() { "unchanged" } else { "" });
        for c in rows {
            let _ = writeln!(s, "  {} {} {}", c.what, c.kind.as_str(), c.key);
            for f in &c.fields {
                if c.what == "appears" {
                    let _ = writeln!(s, "      {}: {}", f.field, show(&f.after));
                } else {
                    let _ = writeln!(s, "      {}: {} -> {}", f.field, show(&f.before), show(&f.after));
                }
            }
        }
    }
    let _ = writeln!(s, "\nEvery row the import writes:");
    for c in &p.changes {
        let _ =
            writeln!(s, "  {} {} {} [{:?}]", if c.insert { "new" } else { "update" }, c.kind.as_str(), c.key, c.class);
        for f in &c.fields {
            let mark = if f.conflict { "  CONFLICT (replaces a console edit)" } else { "" };
            if c.insert {
                let _ = writeln!(s, "      {}: {}{mark}", f.field, show(&f.after));
            } else {
                let _ = writeln!(s, "      {}: {} -> {}{mark}", f.field, show(&f.before), show(&f.after));
            }
        }
    }
    if p.conflicts > 0 {
        let _ = writeln!(
            s,
            "\n{} field(s) replace a console edit. Copy the console's value into the seed, or apply with --accept-conflicts {}.",
            p.conflicts, p.conflicts
        );
    }
    if !p.live_only.is_empty() {
        let _ = writeln!(s, "\nOnly in the hub (kept; add them to the seed so git holds the whole roadmap):");
        for r in &p.live_only {
            let _ = writeln!(s, "  {} {}", r.kind.as_str(), r.key);
        }
    }
    if !p.unmatched_targets.is_empty() {
        let _ = writeln!(s, "\nTarget names no platform target has (not linked): {}", p.unmatched_targets.join(", "));
    }
    // The full digest is printed, not only the code: the apply needs all 64 characters, the word names the first 8.
    let _ = writeln!(s, "\ndigest {}", p.digest);
    if !p.is_empty() {
        let _ = writeln!(s, "apply with: content-hub seed --path <the same file> --expect {}", p.digest);
    }
    s
}

/// Unit tests for this module.
#[cfg(test)]
mod tests {
    use super::*;

    /// The seed of [`raw_seed`], parsed.
    fn seed() -> SeedFile {
        serde_json::from_value(raw_seed()).expect("a valid seed")
    }

    /// The live target names: `main` exists on DISCORD.
    fn targets() -> BTreeMap<String, BTreeSet<String>> {
        BTreeMap::from([("DISCORD".to_owned(), BTreeSet::from(["main".to_owned()]))])
    }

    /// The plan of `s` against `live`, with bases that say every row was imported exactly as it is.
    fn plan_against(s: &SeedFile, live: &Roadmap) -> Plan {
        let bases = imported_as(live);
        plan(s, "abc", live, &targets(), &bases).expect("plan")
    }

    /// Bases saying each live row was last imported with exactly its live values (no console edit).
    fn imported_as(live: &Roadmap) -> Bases {
        let mut b = Bases::new();
        for kind in Kind::ALL {
            for (k, f) in live.rows(kind) {
                b.insert((kind, k.clone()), Base::Imported(f.clone()));
            }
        }
        b
    }

    /// The live roadmap after importing `s` (what the store would read back).
    fn live_after(s: &SeedFile) -> Roadmap {
        desired(s, &targets()).0
    }

    /// Into an empty hub every row is new; the public phase and item appear, hidden ones do not; class C3.
    #[test]
    fn a_first_import_inserts_everything_and_exposes_only_the_visible_rows() {
        let p = plan_against(&seed(), &Roadmap::default());
        assert_eq!(p.changes.len(), 5);
        assert!(p.changes.iter().all(|c| c.insert));
        assert_eq!(p.class, Class::C3);
        let people: Vec<(&str, &str)> =
            p.public.iter().filter(|c| c.audience == "people").map(|c| (c.kind.as_str(), c.key.as_str())).collect();
        assert_eq!(people, vec![("phase", "now"), ("item", "shown")]);
        assert!(p.public.iter().all(|c| c.what == "appears"));
        assert_eq!(p.unmatched_targets, vec!["t1: nowhere"]);
        assert!(p.live_only.is_empty());
    }

    /// The same seed against the state it produced is an empty plan, and an empty plan's digest is still stable.
    #[test]
    fn re_planning_the_imported_seed_is_empty() {
        let live = live_after(&seed());
        let p = plan_against(&seed(), &live);
        assert!(p.is_empty(), "{p:#?}");
        assert!(p.public.is_empty());
        assert_eq!(p.class, Class::C0);
        assert_eq!(p.digest, plan_against(&seed(), &live).digest);
    }

    /// One change of each class, classified from what it sets and where the row is visible.
    #[test]
    fn each_kind_of_change_gets_its_class() {
        let live = live_after(&seed());
        let with = |f: &dyn Fn(&mut Value)| {
            let mut v = raw_seed();
            f(&mut v);
            plan_against(&serde_json::from_value(v).expect("seed"), &live)
        };
        // A task's title: internal.
        assert_eq!(with(&|v| v["tasks"][0]["title"] = json!("Do it now")).class, Class::C0);
        // A hidden item's public text: still internal (nobody sees it).
        assert_eq!(with(&|v| v["items"][1]["public_title"] = json!("Soon")).class, Class::C0);
        // A visible item's internal title: internal.
        assert_eq!(with(&|v| v["items"][0]["internal_title"] = json!("renamed")).class, Class::C0);
        // A visible item's status: public progress.
        assert_eq!(with(&|v| v["items"][0]["status"] = json!("in_progress")).class, Class::C1);
        // A visible phase's window: public progress.
        assert_eq!(with(&|v| v["phases"][0]["window_end"] = json!("2027-03-01T00:00:00Z")).class, Class::C1);
        // A visible item's public title: public wording.
        assert_eq!(with(&|v| v["items"][0]["public_title"] = json!("Shown, better")).class, Class::C2);
        // A hidden item made visible: exposure.
        let p = with(&|v| {
            v["items"][1]["visible_human"] = json!(true);
        });
        assert_eq!(p.class, Class::C3);
        assert!(p.public.iter().any(|c| c.audience == "people" && c.key == "hidden" && c.what == "appears"));
        assert!(!p.public.iter().any(|c| c.audience == "bots"));
        // A visible item moved into a hidden phase: it disappears, exposure.
        let p = with(&|v| v["items"][0]["phase"] = json!("later"));
        assert_eq!(p.class, Class::C3);
        assert!(p.public.iter().any(|c| c.key == "shown" && c.what == "disappears"));
        // A phase hidden: every item in it disappears too.
        let p = with(&|v| v["phases"][0]["visible_bot"] = json!(false));
        assert_eq!(p.class, Class::C3);
        let gone: Vec<&str> = p.public.iter().filter(|c| c.audience == "bots").map(|c| c.key.as_str()).collect();
        assert_eq!(gone, vec!["now", "shown"]);
    }

    /// A seed with one public phase holding a public and a hidden item, a hidden phase, and one task on a platform,
    /// as JSON so a test can edit one field.
    fn raw_seed() -> Value {
        json!({
            "schema_version": 1,
            "phases": [
                {"key": "now", "order": 1, "internal_name": "Now", "internal_description": "", "public_name": "Now",
                 "public_description": "d", "visible_human": true, "visible_bot": true},
                {"key": "later", "order": 2, "internal_name": "Later", "internal_description": "", "public_name": "Later",
                 "public_description": "", "visible_human": false, "visible_bot": false}
            ],
            "items": [
                {"key": "shown", "phase": "now", "type": "engineering", "internal_title": "in", "internal_description": "",
                 "public_title": "Shown", "public_description": "pd", "visible_human": true, "visible_bot": true, "status": "planned"},
                {"key": "hidden", "phase": "now", "type": "engineering", "internal_title": "secret", "internal_description": "",
                 "visible_human": false, "visible_bot": false, "status": "planned"}
            ],
            "tasks": [
                {"key": "t1", "item": "shown", "task_type": "ENGINEERING", "title": "Do it", "platforms": ["DISCORD"],
                 "targets": ["main", "nowhere"], "status": "planned"}
            ]
        })
    }

    /// A console edit after the last import is a conflict whether the seed changes the field or would put back the
    /// imported value; a field the console did not touch is not; the plan's class rises to at least C2.
    #[test]
    fn a_console_edit_the_import_would_replace_is_a_conflict() {
        let imported = live_after(&seed());
        let bases = imported_as(&imported);
        // The console moved the task to in_progress after the import.
        let mut live = imported.clone();
        live.tasks.get_mut("t1").expect("t1").insert("status".into(), json!("in_progress"));
        // The same seed would put `planned` back: a conflict on a C0 row, so the plan is C2.
        let p = plan(&seed(), "abc", &live, &targets(), &bases).expect("plan");
        assert_eq!(p.conflicts, 1);
        assert_eq!(p.class, Class::C2);
        let f = &p.changes[0].fields[0];
        assert_eq!((f.field.as_str(), f.conflict), ("status", true));
        // A seed that agrees with the console has nothing to change and no conflict.
        let mut v = raw_seed();
        v["tasks"][0]["status"] = json!("in_progress");
        let agreed: SeedFile = serde_json::from_value(v).expect("seed");
        assert!(plan(&agreed, "abc", &live, &targets(), &bases).expect("plan").is_empty());
        // A seed change to another field of the same row is not a conflict.
        let mut v = raw_seed();
        v["tasks"][0]["status"] = json!("in_progress");
        v["tasks"][0]["title"] = json!("Do it well");
        let other: SeedFile = serde_json::from_value(v).expect("seed");
        let p = plan(&other, "abc", &live, &targets(), &bases).expect("plan");
        assert_eq!((p.conflicts, p.class), (0, Class::C0));
    }

    /// Without a per-row record, a row the console touched after the last import makes every change to it a conflict.
    #[test]
    fn rows_without_an_import_record_fall_back_to_the_console_touch_rule() {
        let live = live_after(&seed());
        let mut v = raw_seed();
        v["tasks"][0]["title"] = json!("Changed");
        let changed: SeedFile = serde_json::from_value(v).expect("seed");
        let edited = Bases::from([((Kind::Task, "t1".to_owned()), Base::Unknown { edited: true })]);
        assert_eq!(plan(&changed, "abc", &live, &targets(), &edited).expect("plan").conflicts, 1);
        let untouched = Bases::from([((Kind::Task, "t1".to_owned()), Base::Unknown { edited: false })]);
        assert_eq!(plan(&changed, "abc", &live, &targets(), &untouched).expect("plan").conflicts, 0);
    }

    /// The digest changes with the seed's hash, with any live row and with the changes; it ignores input order.
    #[test]
    fn the_digest_binds_the_seed_the_live_state_and_the_changes() {
        let live = live_after(&seed());
        let mut v = raw_seed();
        v["items"][0]["status"] = json!("done");
        let s: SeedFile = serde_json::from_value(v).expect("seed");
        let base = plan_against(&s, &live);
        assert_eq!(base.digest.len(), 64);
        assert_eq!(base.code(), &base.digest[..8]);
        // Another seed hash.
        assert_ne!(plan(&s, "abd", &live, &targets(), &imported_as(&live)).expect("plan").digest, base.digest);
        // Another live value (the plan now also puts the seed's value back).
        let mut other = live.clone();
        other.tasks.get_mut("t1").expect("t1").insert("description".into(), json!("edited"));
        assert_ne!(plan(&s, "abc", &other, &targets(), &imported_as(&live)).expect("plan").digest, base.digest);
        // A row the hub alone holds.
        let mut extra = live.clone();
        extra.tasks.insert("console-only".into(), live.tasks["t1"].clone());
        let p = plan(&s, "abc", &extra, &targets(), &imported_as(&live)).expect("plan");
        assert_ne!(p.digest, base.digest);
        assert_eq!(p.live_only, vec![LiveOnly { kind: Kind::Task, key: "console-only".into() }]);
        // The same inputs built in another order give the same digest (maps are ordered).
        let mut reordered = Roadmap::default();
        for (k, f) in live.tasks.iter().rev() {
            reordered.tasks.insert(k.clone(), f.clone());
        }
        for (k, f) in live.items.iter().rev() {
            reordered.items.insert(k.clone(), f.clone());
        }
        for (k, f) in live.phases.iter().rev() {
            reordered.phases.insert(k.clone(), f.clone());
        }
        assert_eq!(plan_against(&s, &reordered).digest, base.digest);
    }

    /// The file hash is the SHA-256 of the bytes in lowercase hexadecimal (the empty input's well-known value).
    #[test]
    fn the_seed_hash_is_lowercase_hex_sha256() {
        assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    }

    /// Visibility follows the views: a phase by its flags, an item only with its phase, a task never.
    #[test]
    fn audiences_follow_the_public_views() {
        let r = live_after(&seed());
        assert_eq!(audiences(&r, Kind::Phase, "now"), BTreeSet::from(["people", "bots"]));
        assert_eq!(audiences(&r, Kind::Phase, "later"), BTreeSet::new());
        assert_eq!(audiences(&r, Kind::Item, "shown"), BTreeSet::from(["people", "bots"]));
        assert_eq!(audiences(&r, Kind::Item, "hidden"), BTreeSet::new());
        assert_eq!(audiences(&r, Kind::Task, "t1"), BTreeSet::new());
        assert_eq!(audiences(&r, Kind::Item, "absent"), BTreeSet::new());
    }

    /// The rendered plan leads with the code and class, lists the public change, marks a conflict and names the digest.
    #[test]
    fn the_rendered_plan_shows_the_public_change_first() {
        let imported = live_after(&seed());
        let mut live = imported.clone();
        live.items.get_mut("shown").expect("shown").insert("status".into(), json!("in_progress"));
        let mut v = raw_seed();
        v["items"][0]["status"] = json!("done");
        let s: SeedFile = serde_json::from_value(v).expect("seed");
        let p = plan(&s, "abc", &live, &targets(), &imported_as(&imported)).expect("plan");
        let text = render(&p);
        assert!(text.starts_with(&format!("seed plan {} — class C2", p.code())), "{text}");
        let public = text.find("Public roadmap for people").expect("public section");
        let rows = text.find("Every row the import writes").expect("rows section");
        assert!(public < rows);
        assert!(text.contains(r#"status: "in_progress" -> "done""#), "{text}");
        assert!(text.contains("CONFLICT"), "{text}");
        assert!(text.contains("--accept-conflicts 1"), "{text}");
        assert!(text.contains(&format!("--expect {}", p.digest)), "{text}");
        // An empty plan says so and offers nothing to apply.
        let empty = render(&plan_against(&seed(), &imported));
        assert!(empty.contains("Nothing to import"), "{empty}");
        assert!(!empty.contains("apply with"), "{empty}");
    }
}
