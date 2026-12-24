//! The seed import: the generic platform definitions and an instance roadmap seed, upserted by code and key in one
//! transaction. Validation happens first (`content_hub_core::seed::validate`); this module only writes.

use std::collections::BTreeMap;

use content_hub_core::platforms::DefinitionsFile;
use content_hub_core::seed::SeedFile;
use serde::Serialize;
use sqlx::PgConnection;
use time::OffsetDateTime;

use super::{audit, items, phases, platforms, tasks};
use crate::Result;

/// What a seed import did.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SeedReport {
    /// Platform definitions inserted.
    pub definitions_inserted: usize,
    /// Platform definitions refreshed.
    pub definitions_refreshed: usize,
    /// Phases imported.
    pub phases: usize,
    /// Items imported.
    pub items: usize,
    /// Tasks imported.
    pub tasks: usize,
    /// Target names a task mentions that do not exist (yet) on its platforms.
    pub unmatched_targets: Vec<String>,
}

/// Insert or refresh every generic definition.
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

/// Upsert a validated instance seed.
pub async fn apply_seed(tx: &mut PgConnection, seed: &SeedFile, actor: &str, report: &mut SeedReport) -> Result<()> {
    // Ids by key, so items can find their phase.
    let mut phase_ids = BTreeMap::new();
    for p in &seed.phases {
        // A phase with the same key is updated, so re-running a seed is safe.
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
        // Remember the phase's id for the items.
        phase_ids.insert(p.key.as_str(), row.id);
        // Count it for the report.
        report.phases += 1;
    }
    // Ids by key, so tasks can find their item.
    let mut item_ids = BTreeMap::new();
    // The last position given in each phase: the public roadmap lists a phase's items in the order of the file.
    let mut positions: BTreeMap<&str, i32> = BTreeMap::new();
    for i in &seed.items {
        let position = positions.entry(i.phase.as_str()).or_insert(0);
        *position += 1;
        let row = items::upsert(
            tx,
            &items::ItemFields {
                // The validated seed guarantees the phase exists.
                phase_id: phase_ids[i.phase.as_str()],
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
        // Remember the item's id for the tasks.
        item_ids.insert(i.key.as_str(), row.id);
        // Count it for the report.
        report.items += 1;
    }
    let mut task_ids = BTreeMap::new();
    for t in &seed.tasks {
        let row = tasks::upsert(
            tx,
            &tasks::TaskFields {
                // The validated seed guarantees the item exists.
                roadmap_item_id: t.item.as_deref().map(|k| item_ids[k]),
                key: t.key.clone(),
                task_type: t.task_type.as_str().to_owned(),
                title: t.title.clone(),
                description: t.description.clone(),
                scheduled_at: t.scheduled_at,
                review_interval_days: t.review_interval_days,
                next_review_at: t
                    .review_interval_days
                    // A recurring task's first review is one interval from now.
                    .map(|d| OffsetDateTime::now_utc() + time::Duration::days(i64::from(d))),
                // A seed never assigns a person.
                assignee_subject: None,
                entity_gated: t.entity_gated,
            },
            t.status.as_str(),
        )
        .await?;
        // Remember the task's id for the dependencies.
        task_ids.insert(t.key.as_str(), row.id);
        // Count it for the report.
        report.tasks += 1;
    }
    for t in &seed.tasks {
        let id = task_ids[t.key.as_str()];
        // Dependencies are set after every task exists, so the order in the file does not matter.
        let deps: Vec<i64> = t.depends_on.iter().map(|d| task_ids[d.as_str()]).collect();
        // Replace the task's dependencies with the file's.
        tasks::set_dependencies(tx, id, &deps).await?;
        // The platform and optional target pairs of this task.
        let mut pairs = Vec::new();
        for code in &t.platforms {
            // A code the database does not know is skipped (the validator reports it when it has the list).
            let Some(def) = platforms::id_by_code(tx, code).await? else { continue };
            // A platform with no named target.
            pairs.push((def, None));
        }
        // A named target is linked only when it exists on one of the task's platforms.
        for name in &t.targets {
            let found = sqlx::query!(
                "SELECT id, platform_definition_id FROM hub.platform_targets WHERE name = $1 AND platform_definition_id = ANY($2::bigint[])",
                name,
                &pairs.iter().map(|(d, _)| *d).collect::<Vec<_>>()
            )
            .fetch_optional(&mut *tx)
            .await?;
            match found {
                Some(r) => pairs.push((r.platform_definition_id, Some(r.id))),
                // Report the ones that did not match instead of failing the import.
                None => report.unmatched_targets.push(format!("{}: {name}", t.key)),
            }
        }
        // Replace the task's platforms with the file's.
        tasks::set_platforms(tx, id, &pairs).await?;
    }
    audit::record(
        tx,
        actor,
        // The import is audited as one entry, with the counts and not the content.
        "seed.import",
        "seed",
        None,
        None,
        Some(serde_json::json!({ "phases": report.phases, "items": report.items, "tasks": report.tasks })),
    )
    .await?;
    Ok(())
}
