//! The seed import: the generic platform definitions, and an instance roadmap seed planned and imported against the
//! live hub (ADR-0019 in the platform workspace). Validation happens first (`content_hub_core::seed::validate`); the
//! plan itself is pure (`content_hub_core::seed_plan`); this module reads what the plan needs and writes what it says.
//!
//! - [`plan`] reads the live roadmap and what each row's last import wrote, and returns the plan. Run it in a
//!   transaction made read-only with [`set_read_only`] and nothing can be written.
//! - [`import`] locks the roadmap tables, plans again inside its transaction, refuses when the digest differs from the
//!   reviewed one (or when none was given and the hub already holds a roadmap), and then writes only the rows that
//!   change, each with its own audit entry, so an import that changes nothing leaves every row as it was.

use std::collections::{BTreeMap, BTreeSet};

use content_hub_core::platforms::DefinitionsFile;
use content_hub_core::seed::SeedFile;
use content_hub_core::seed_plan::{self, Base, Bases, Change, Fields, ItemRow, Kind, PhaseRow, Plan, Roadmap, TaskRow};
use serde::Serialize;
use serde_json::Value;
use sqlx::PgConnection;
use time::OffsetDateTime;

use super::{audit, items, phases, platforms, tasks};
use crate::{Result, StoreError};

/// The actions of the per-row import entries; the plan reads the newest one of each row as what the seed last wrote.
const ROW_ACTIONS: [&str; 3] = ["seed.phase", "seed.item", "seed.task"];

/// What a seed import did. The CLI prints it as JSON after the import commits, so the operator can compare the counts
/// with the plan they reviewed (each count equals the number of rows of that kind in the plan's change list).
#[derive(Debug, Clone, Default, Serialize)]
pub struct SeedReport {
    /// Platform definitions inserted.
    pub definitions_inserted: usize,
    /// Platform definitions refreshed.
    pub definitions_refreshed: usize,
    /// Phases written (inserted or changed).
    pub phases: usize,
    /// Items written.
    pub items: usize,
    /// Tasks written.
    pub tasks: usize,
    /// Rows that did not change but whose import record was renewed, so the next plan compares against the seed they agree with.
    pub rebaselined: usize,
    /// Console edits the import replaced (accepted by count).
    pub conflicts_replaced: usize,
    /// The digest of the plan the import applied (empty when no instance seed was imported).
    pub digest: String,
    /// Target names a task mentions that do not exist (yet) on its platforms.
    pub unmatched_targets: Vec<String>,
}

/// Insert or refresh every generic definition. The definitions are generic platform facts, not operator data, so they
/// are refreshed on every run without a plan: they never appear in the public roadmap and carry no wording to review.
pub async fn apply_definitions(tx: &mut PgConnection, file: &DefinitionsFile, report: &mut SeedReport) -> Result<()> {
    for d in &file.definitions {
        // A map as a JSON value for a `jsonb` column.
        let s = |v: &BTreeMap<String, serde_json::Value>| serde_json::to_value(v).unwrap_or_default();
        // Insert the definition, or refresh the fields the file owns; the result says which.
        let inserted = platforms::upsert_generic(
            tx,
            &platforms::SeedDefinition {
                code: &d.code,
                name: &d.name,
                category: d.category.as_str(),
                posting_mode: d.posting_mode.as_str(),
                counting_method: d.counting_method.map(|m| m.as_str()),
                // A limit too large for the column is dropped rather than wrapped.
                primary_limit: d.primary_limit.and_then(|l| i32::try_from(l).ok()),
                secondary_limits: s(&d.secondary_limits),
                markup: d.markup.as_str(),
                supports_media: d.supports_media,
                base_url: d.base_url.as_deref(),
                url_templates: serde_json::to_value(&d.url_templates).unwrap_or_default(),
                cost_model: s(&d.cost_model),
                enabled: d.enabled,
                notes: &d.notes,
            },
        )
        .await?;
        if inserted {
            // A new definition.
            report.definitions_inserted += 1;
        } else {
            // An existing definition updated from the file.
            report.definitions_refreshed += 1;
        }
    }
    // Everything above ran in the caller's transaction, so a failure rolls the whole import back.
    Ok(())
}

/// The live roadmap as the plan compares it, with each row's id and the live target names by platform code.
#[derive(Debug, Clone, Default)]
pub struct Live {
    /// Every row's file-owned fields.
    pub roadmap: Roadmap,
    /// Each row's id, by kind and key.
    pub ids: BTreeMap<(Kind, String), i64>,
    /// The names of the live platform targets, by platform code.
    pub targets: BTreeMap<String, BTreeSet<String>>,
}

/// Make the caller's transaction read-only. It must be the transaction's first statement; PostgreSQL then refuses
/// every write in it (INSERT, UPDATE, DELETE, DDL), so a plan cannot change the hub even through a bug.
pub async fn set_read_only(tx: &mut PgConnection) -> Result<()> {
    // A statement, not a connection setting: it ends with the transaction, so a pooled connection is not left read-only.
    sqlx::query("SET TRANSACTION READ ONLY").execute(tx).await?;
    Ok(())
}

/// Read every roadmap row, its relations and the live target names.
pub async fn read_live(c: &mut PgConnection) -> Result<Live> {
    let mut live = Live::default();
    // Phases: every column the seed owns. Database-owned columns (timestamps, public ids) are left out on purpose, so a
    // row that only differs in them plans as unchanged and a no-op import moves nothing the public views show.
    for r in sqlx::query!(
        "SELECT id, key, sort_order, internal_name, internal_description, public_name, public_description, window_start,
                window_end, visible_human, visible_bot
           FROM hub.roadmap_phases"
    )
    .fetch_all(&mut *c)
    .await?
    {
        // Through the same row type the seed side uses, so both sides produce `Fields` with the same names and formats.
        let row = PhaseRow {
            sort_order: r.sort_order,
            internal_name: r.internal_name,
            internal_description: r.internal_description,
            public_name: r.public_name,
            public_description: r.public_description,
            window_start: r.window_start,
            window_end: r.window_end,
            visible_human: r.visible_human,
            visible_bot: r.visible_bot,
        };
        // The id is kept apart from the fields: the plan compares by key (ids differ between hubs), the writes need ids.
        live.ids.insert((Kind::Phase, r.key.clone()), r.id);
        live.roadmap.phases.insert(r.key, row.fields());
    }
    // Items, with their phase named by key (the seed names it so), joined here rather than resolved one by one.
    for r in sqlx::query!(
        "SELECT i.id, i.key, p.key AS phase_key, i.item_type, i.internal_title, i.internal_description, i.public_title,
                i.public_description, i.visible_human, i.visible_bot, i.status, i.planned_at, i.due_at, i.public_due_at,
                i.sort_order
           FROM hub.roadmap_items i JOIN hub.roadmap_phases p ON p.id = i.phase_id"
    )
    .fetch_all(&mut *c)
    .await?
    {
        // `sort_order` is read as stored: the plan compares it with the position the seed's file order gives.
        let row = ItemRow {
            phase: r.phase_key,
            item_type: r.item_type,
            internal_title: r.internal_title,
            internal_description: r.internal_description,
            public_title: r.public_title,
            public_description: r.public_description,
            visible_human: r.visible_human,
            visible_bot: r.visible_bot,
            status: r.status,
            planned_at: r.planned_at,
            due_at: r.due_at,
            public_due_at: r.public_due_at,
            sort_order: r.sort_order,
        };
        // Same split as for phases: key-addressed fields for the plan, the id for the writes.
        live.ids.insert((Kind::Item, r.key.clone()), r.id);
        live.roadmap.items.insert(r.key, row.fields());
    }
    // Each task's dependencies and platforms, by the task's key.
    let mut deps: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for r in sqlx::query!(
        "SELECT t.key AS task_key, d.key AS dep_key
           FROM hub.task_dependencies x
           JOIN hub.tasks t ON t.id = x.task_id
           JOIN hub.tasks d ON d.id = x.depends_on_task_id"
    )
    .fetch_all(&mut *c)
    .await?
    {
        deps.entry(r.task_key).or_default().insert(r.dep_key);
    }
    // Each task's platforms as (code, target name) pairs: the seed names targets, and a target that does not exist yet
    // stays a bare code, so the pairs compare equal with what `seed_plan::desired` resolves from the same names.
    let mut task_platforms: BTreeMap<String, BTreeSet<(String, Option<String>)>> = BTreeMap::new();
    for r in sqlx::query!(
        r#"SELECT t.key AS task_key, d.code, g.name AS "target_name?"
             FROM hub.task_platforms tp
             JOIN hub.tasks t ON t.id = tp.task_id
             JOIN hub.platform_definitions d ON d.id = tp.platform_definition_id
             LEFT JOIN hub.platform_targets g ON g.id = tp.platform_target_id"#
    )
    .fetch_all(&mut *c)
    .await?
    {
        task_platforms.entry(r.task_key).or_default().insert((r.code, r.target_name));
    }
    // Tasks last, so each takes its relations from the two maps above (a task without any gets empty sets, which is
    // what the seed's empty lists plan as). The item is optional: a task need not belong to the roadmap.
    for r in sqlx::query!(
        r#"SELECT t.id, t.key, i.key AS "item_key?", t.task_type, t.title, t.description, t.status, t.scheduled_at,
                  t.review_interval_days, t.entity_gated
             FROM hub.tasks t LEFT JOIN hub.roadmap_items i ON i.id = t.roadmap_item_id"#
    )
    .fetch_all(&mut *c)
    .await?
    {
        // `next_review_at` is not a seed field: the hub owns it (the console moves it on review), so it is not compared.
        let row = TaskRow {
            item: r.item_key,
            task_type: r.task_type,
            title: r.title,
            description: r.description,
            status: r.status,
            scheduled_at: r.scheduled_at,
            review_interval_days: r.review_interval_days,
            entity_gated: r.entity_gated,
            depends_on: deps.remove(&r.key).unwrap_or_default(),
            platforms: task_platforms.remove(&r.key).unwrap_or_default(),
        };
        live.ids.insert((Kind::Task, r.key.clone()), r.id);
        live.roadmap.tasks.insert(r.key, row.fields());
    }
    // The live target names by platform: the plan links a task to a target only when the name exists, and lists the
    // names that do not as unmatched (the console creates targets; the seed only names them).
    for r in sqlx::query!(
        "SELECT d.code, g.name FROM hub.platform_targets g JOIN hub.platform_definitions d ON d.id = g.platform_definition_id"
    )
    .fetch_all(&mut *c)
    .await?
    {
        live.targets.entry(r.code).or_default().insert(r.name);
    }
    Ok(live)
}

/// What each live row's last import wrote: the newest per-row import entry, or, for a row without one, whether the
/// console created it or touched it after the last import (the conservative rule for rows imported before per-row
/// entries existed).
pub async fn read_bases(c: &mut PgConnection, live: &Live) -> Result<Bases> {
    // The newest per-row import entry of each row: its `after` is the row as the seed last wrote it.
    // `DISTINCT ON` with `id DESC` keeps one entry per row, the newest; the audit log is append-only, so an older entry can
    // never be rewritten to look newer.
    let mut imported: BTreeMap<(String, String), Value> = BTreeMap::new();
    for r in sqlx::query!(
        r#"SELECT DISTINCT ON (entity_type, entity_id) entity_type, entity_id AS "entity_id!", after
             FROM hub.audit_log
            WHERE action = ANY($1::text[]) AND entity_id IS NOT NULL
            ORDER BY entity_type, entity_id, id DESC"#,
        &ROW_ACTIONS.map(str::to_owned)[..]
    )
    .fetch_all(&mut *c)
    .await?
    {
        if let Some(after) = r.after {
            imported.insert((r.entity_type, r.entity_id), after);
        }
    }
    // The time of the last summary entry: before per-row entries existed it is the only record of an import, so the
    // fallback rule below treats anything the console did after it as an edit the seed does not know about.
    let last_import: Option<OffsetDateTime> =
        sqlx::query_scalar!("SELECT max(at) FROM hub.audit_log WHERE action = 'seed.import'")
            .fetch_one(&mut *c)
            .await?;
    // Rows the console created, or touched after the last import.
    // A console-created row is always "edited" (the seed never wrote it); with no import ever, every console action counts.
    let mut touched: BTreeSet<(String, String)> = BTreeSet::new();
    for r in sqlx::query!(
        r#"SELECT DISTINCT entity_type, entity_id AS "entity_id!"
             FROM hub.audit_log
            WHERE entity_type IN ('phase', 'item', 'task') AND entity_id IS NOT NULL AND action NOT LIKE 'seed.%'
              AND (action LIKE '%.create' OR $1::timestamptz IS NULL OR at > $1)"#,
        last_import
    )
    .fetch_all(&mut *c)
    .await?
    {
        touched.insert((r.entity_type, r.entity_id));
    }
    // One base per live row; rows only in the seed need none (they plan as inserts, which cannot conflict).
    let mut bases = Bases::new();
    for ((kind, key), id) in &live.ids {
        let entity = (kind.as_str().to_owned(), id.to_string());
        let base = match imported.get(&entity) {
            Some(Value::Object(m)) => Base::Imported(m.iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
            // An entry whose `after` is not an object cannot be a base; the row falls back to the console rule.
            _ => Base::Unknown { edited: touched.contains(&entity) },
        };
        bases.insert((*kind, key.clone()), base);
    }
    Ok(bases)
}

/// A plan with what it was made from. The import needs the same live rows and bases to write the audit entries, so
/// they travel with the plan instead of being read a second time (a second read could see a different state).
#[derive(Debug, Clone)]
pub struct Planned {
    /// The plan.
    pub plan: Plan,
    /// The live state it compared.
    pub live: Live,
    /// What each live row's last import wrote.
    pub bases: Bases,
}

/// The plan for importing `seed` (whose file bytes hash to `seed_sha256`) into the hub, with what it was made from.
/// Reads only.
pub async fn plan(c: &mut PgConnection, seed: &SeedFile, seed_sha256: &str) -> Result<Planned> {
    // Both reads run in the caller's transaction, so the bases describe the same snapshot as the live rows.
    let live = read_live(c).await?;
    let bases = read_bases(c, &live).await?;
    // A seed that cannot be made canonical is refused, not planned partially: the digest must cover everything.
    let plan = seed_plan::plan(seed, seed_sha256, &live.roadmap, &live.targets, &bases)
        .map_err(|e| StoreError::Refused(e.to_string()))?;
    Ok(Planned { plan, live, bases })
}

/// What binds an import to the plan the maintainer reviewed.
#[derive(Debug, Clone, Copy)]
pub struct ImportOptions<'a> {
    /// The SHA-256 of the seed file's bytes.
    pub seed_sha256: &'a str,
    /// The reviewed plan's digest. Required once the hub holds any roadmap row; the first import into an empty hub
    /// (the rebuild) may omit it.
    pub expect: Option<&'a str>,
    /// How many console edits the import may replace: it must equal the plan's count when there are any.
    pub accept_conflicts: usize,
}

/// Import a validated seed in the caller's transaction: lock the roadmap, plan again, refuse unless the plan is the
/// reviewed one, then write only what changes. Returns the plan that was applied.
pub async fn import(
    tx: &mut PgConnection,
    seed: &SeedFile,
    opts: &ImportOptions<'_>,
    actor: &str,
    report: &mut SeedReport,
) -> Result<Plan> {
    // Console writes to the roadmap wait until this transaction ends (readers do not), so the plan made below is the
    // state the writes apply to.
    sqlx::query(
        "LOCK TABLE hub.roadmap_phases, hub.roadmap_items, hub.tasks, hub.task_dependencies, hub.task_platforms
           IN SHARE ROW EXCLUSIVE MODE",
    )
    .execute(&mut *tx)
    .await?;
    // The plan made under the lock is the one applied; the reviewed digest only decides whether it may be.
    let Planned { plan, live, bases } = plan(tx, seed, opts.seed_sha256).await?;
    // The refusal names the new plan's code, so the operator can see at once that it is not the one they reviewed.
    match opts.expect {
        Some(d) if d != plan.digest => {
            return Err(StoreError::Refused(format!(
                "the hub or the seed changed since the reviewed plan: this import would be plan {} (expected {}); plan again and review it",
                plan.code(),
                d.get(..8).unwrap_or(d)
            )));
        }
        None if !live.roadmap.is_empty() => {
            return Err(StoreError::Refused(
                "the hub already holds a roadmap: run `content-hub seed --path <file> --plan`, review the plan, then import with --expect <its digest>"
                    .to_owned(),
            ));
        }
        _ => {}
    }
    // Equal, not "at least": a count that no longer matches means the conflicts changed since the review (D214 OQ3).
    if plan.conflicts > 0 && opts.accept_conflicts != plan.conflicts {
        return Err(StoreError::Refused(format!(
            "the plan replaces {} console edit(s); copy the console's values into the seed, or import with --accept-conflicts {}",
            plan.conflicts, plan.conflicts
        )));
    }
    apply(tx, seed, &Planned { plan: plan.clone(), live, bases }, actor, report).await?;
    Ok(plan)
}

/// The changed rows of a plan, by kind and key. The writes walk the seed in file order (parents first) and look each
/// row up here, so a row absent from the plan is skipped without a comparison of its own.
fn changes_by_key(plan: &Plan) -> BTreeMap<(Kind, &str), &Change> {
    plan.changes.iter().map(|c| ((c.kind, c.key.as_str()), c)).collect()
}

/// Whether a change sets any of the row's own columns (not only its dependencies or platforms). Relations live in
/// their own tables, so a change to them alone must not upsert the task row and move its `updated_at`.
fn sets_columns(c: &Change) -> bool {
    c.insert || c.fields.iter().any(|f| f.field != "depends_on" && f.field != "platforms")
}

/// Whether a change sets the named field (used for the two relation fields, which are written separately).
fn sets(c: &Change, field: &str) -> bool {
    c.fields.iter().any(|f| f.field == field)
}

/// Record one row's import: its fields before (absent for a new row) and as the seed writes them. The newest such
/// entry is what the next plan compares the live row with.
async fn record_row(
    tx: &mut PgConnection,
    actor: &str,
    kind: Kind,
    id: i64,
    before: Option<&Fields>,
    after: &Fields,
) -> Result<()> {
    // The audit table stores `jsonb`; a `BTreeMap` keeps the keys sorted, so equal rows give equal JSON and the next
    // plan's comparison with this entry is exact.
    let json = |f: &Fields| Value::Object(f.iter().map(|(k, v)| (k.clone(), v.clone())).collect());
    audit::record(
        tx,
        actor,
        &format!("seed.{}", kind.as_str()),
        kind.as_str(),
        Some(id.to_string()),
        before.map(json),
        Some(json(after)),
    )
    .await
}

/// Write what the plan says: each changed row (parents first), the relations of each changed task, one audit entry per
/// written row, a renewed import record for rows that agree with the seed but whose record does not, and one summary.
async fn apply(
    tx: &mut PgConnection,
    seed: &SeedFile,
    planned: &Planned,
    actor: &str,
    report: &mut SeedReport,
) -> Result<()> {
    let Planned { plan, live, bases } = planned;
    // Every write below is decided by the plan alone; nothing here compares rows again, so the import cannot do more
    // than the reviewed plan lists.
    let changed = changes_by_key(plan);
    // The rows as the seed wants them (the same function the plan used), for the audit entries and the relations.
    let (want, unmatched) = seed_plan::desired(seed, &live.targets);
    report.unmatched_targets = unmatched;
    report.digest = plan.digest.clone();
    report.conflicts_replaced = plan.conflicts;
    // New rows get ids as they are written; later rows (items under a new phase) look their parents up here.
    let mut ids = live.ids.clone();
    // Phases first: items reference them by id.
    for p in &seed.phases {
        let Some(change) = changed.get(&(Kind::Phase, p.key.as_str())) else { continue };
        let row = phases::upsert(
            tx,
            &phases::PhaseFields {
                key: p.key.clone(),
                sort_order: p.order,
                internal_name: p.internal_name.clone(),
                internal_description: p.internal_description.clone(),
                public_name: p.public_name.clone(),
                public_description: p.public_description.clone(),
                window_start: p.window_start,
                window_end: p.window_end,
                visible_human: p.visible_human,
                visible_bot: p.visible_bot,
            },
        )
        .await?;
        ids.insert((Kind::Phase, p.key.clone()), row.id);
        record_row(
            tx,
            actor,
            Kind::Phase,
            row.id,
            (!change.insert).then(|| &live.roadmap.phases[&p.key]),
            &want.phases[&p.key],
        )
        .await?;
        report.phases += 1;
    }
    // A phase's items are numbered in the order of the file (the plan compared the same numbers).
    let mut positions: BTreeMap<&str, i32> = BTreeMap::new();
    for i in &seed.items {
        let position = positions.entry(i.phase.as_str()).or_insert(0);
        *position += 1;
        // The position is counted for every item, changed or not, so a changed item gets the number the plan compared.
        let Some(change) = changed.get(&(Kind::Item, i.key.as_str())) else { continue };
        let row = items::upsert(
            tx,
            &items::ItemFields {
                // The validated seed guarantees the phase exists, and phases are written first.
                phase_id: ids[&(Kind::Phase, i.phase.clone())],
                key: i.key.clone(),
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
            },
        )
        .await?;
        ids.insert((Kind::Item, i.key.clone()), row.id);
        record_row(
            tx,
            actor,
            Kind::Item,
            row.id,
            (!change.insert).then(|| &live.roadmap.items[&i.key]),
            &want.items[&i.key],
        )
        .await?;
        report.items += 1;
    }
    // Tasks: the row itself only when one of its own columns changes, so a dependency-only change leaves `updated_at`
    // and the review date alone.
    for t in &seed.tasks {
        let Some(change) = changed.get(&(Kind::Task, t.key.as_str())) else { continue };
        let id = if sets_columns(change) {
            let row = tasks::upsert(
                tx,
                &tasks::TaskFields {
                    // The validated seed guarantees the item exists, and items are written first.
                    roadmap_item_id: t.item.as_ref().map(|k| ids[&(Kind::Item, k.clone())]),
                    key: t.key.clone(),
                    task_type: t.task_type.as_str().to_owned(),
                    title: t.title.clone(),
                    description: t.description.clone(),
                    scheduled_at: t.scheduled_at,
                    review_interval_days: t.review_interval_days,
                    // Used on insert and when the interval changes; otherwise the upsert keeps the live review date.
                    next_review_at: t
                        .review_interval_days
                        .map(|d| OffsetDateTime::now_utc() + time::Duration::days(i64::from(d))),
                    // A seed never assigns a person.
                    assignee_subject: None,
                    entity_gated: t.entity_gated,
                },
                t.status.as_str(),
            )
            .await?;
            row.id
        } else {
            // Only the relations change; the task row itself is left as it is.
            ids[&(Kind::Task, t.key.clone())]
        };
        ids.insert((Kind::Task, t.key.clone()), id);
        // Counted whether the row or only its relations changed: both are a written task in the report.
        report.tasks += 1;
    }
    // Relations after every task exists, so the order in the file does not matter.
    for t in &seed.tasks {
        let Some(change) = changed.get(&(Kind::Task, t.key.as_str())) else { continue };
        let id = ids[&(Kind::Task, t.key.clone())];
        // Each relation set is replaced only when the plan says it differs, so an unchanged set is not rewritten.
        if sets(change, "depends_on") {
            let deps: Vec<i64> = t.depends_on.iter().map(|d| ids[&(Kind::Task, d.clone())]).collect();
            tasks::set_dependencies(tx, id, &deps).await?;
        }
        if sets(change, "platforms") {
            // The pairs the plan resolved (a code, with a target name when one is linked), back to ids.
            let pairs: Vec<(String, Option<String>)> =
                serde_json::from_value(want.tasks[&t.key].get("platforms").cloned().unwrap_or_default())
                    .unwrap_or_default();
            let mut ids_pairs = Vec::new();
            for (code, target) in pairs {
                // A code the database does not know is skipped (the validator reports it when it has the list).
                let Some(def) = platforms::id_by_code(tx, &code).await? else { continue };
                let target_id = match target {
                    Some(name) => target_id(tx, def, &name).await?,
                    None => None,
                };
                ids_pairs.push((def, target_id));
            }
            tasks::set_platforms(tx, id, &ids_pairs).await?;
        }
        record_row(
            tx,
            actor,
            Kind::Task,
            id,
            (!change.insert).then(|| &live.roadmap.tasks[&t.key]),
            &want.tasks[&t.key],
        )
        .await?;
    }
    // Rows the plan leaves alone but whose import record says otherwise (a console edit the seed now agrees with, or a
    // row imported before per-row records): renew the record so the next plan compares against what both agree on.
    for kind in Kind::ALL {
        for (key, fields) in want.rows(kind) {
            if changed.contains_key(&(kind, key.as_str())) {
                continue;
            }
            let base = bases.get(&(kind, key.clone()));
            if matches!(base, Some(Base::Imported(b)) if b == fields) {
                continue;
            }
            let Some(id) = ids.get(&(kind, key.clone())) else { continue };
            // Before and after are equal on purpose: nothing changed in the row, only the record of what both agree on.
            record_row(tx, actor, kind, *id, Some(fields), fields).await?;
            report.rebaselined += 1;
        }
    }
    if plan.is_empty() && report.rebaselined == 0 {
        // Nothing was written, so nothing is recorded: a no-op import leaves the hub exactly as it was.
        return Ok(());
    }
    audit::record(
        tx,
        actor,
        // The import's summary: the counts and the plan, not the content (the per-row entries hold that).
        "seed.import",
        "seed",
        None,
        None,
        Some(serde_json::json!({
            "phases": report.phases, "items": report.items, "tasks": report.tasks, "rebaselined": report.rebaselined,
            "conflicts_replaced": report.conflicts_replaced, "seed_sha256": plan.seed_sha256, "digest": plan.digest,
            "class": plan.class,
        })),
    )
    .await?;
    Ok(())
}

/// The id of the target called `name` on the platform definition `def`, if there is one.
async fn target_id(tx: &mut PgConnection, def: i64, name: &str) -> Result<Option<i64>> {
    // Names are not unique per platform; the oldest target wins, which is the one the plan's name check also matched.
    Ok(sqlx::query_scalar!(
        "SELECT id FROM hub.platform_targets WHERE platform_definition_id = $1 AND name = $2 ORDER BY id LIMIT 1",
        def,
        name
    )
    .fetch_optional(tx)
    .await?)
}
