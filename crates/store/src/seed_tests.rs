//! Database tests of the seed plan and import (ADR-0019 in the platform workspace): the plan writes nothing, the
//! import applies only the reviewed plan, a repeated import changes nothing, console edits are refused unless
//! accepted by count, the plan's public projection equals the public views, and a re-import keeps review dates.

use content_hub_core::seed::SeedFile;
use content_hub_core::seed_plan::{self, Kind};
use serde_json::{Value, json};
use sqlx::postgres::PgConnection;
use sqlx::{AssertSqlSafe, Executor};

use crate::StoreError;
use crate::repo::public::{self, Audience};
use crate::repo::seed::{ImportOptions, SeedReport, import, plan, set_read_only};
use crate::require_db;

/// Run a statement that must succeed.
async fn ok(c: &mut PgConnection, sql: &str) {
    c.execute(AssertSqlSafe(sql.to_owned())).await.unwrap_or_else(|e| panic!("{e}\n{sql}"));
}

/// A seed with one public phase holding a public item and a hidden one, a hidden phase, and a recurring task; as JSON
/// so a test can change one field.
fn raw() -> Value {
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
            {"key": "t1", "item": "shown", "task_type": "ENGINEERING", "title": "Do it", "status": "planned",
             "review_interval_days": 7},
            {"key": "t2", "task_type": "ENGINEERING", "title": "Then this", "status": "planned", "depends_on": ["t1"]}
        ]
    })
}

/// A seed from JSON.
fn seed_of(v: Value) -> SeedFile {
    serde_json::from_value(v).expect("a valid seed")
}

/// A stand-in for a seed file's hash: tests name the seed by a label, the import only compares the text.
fn sha_of(v: &Value) -> String {
    seed_plan::sha256_hex(v.to_string().as_bytes())
}

/// Plan `v` in a read-only transaction and return the plan.
async fn plan_of(c: &mut PgConnection, v: &Value) -> seed_plan::Plan {
    ok(c, "BEGIN").await;
    set_read_only(c).await.expect("read only");
    let p = plan(c, &seed_of(v.clone()), &sha_of(v)).await.expect("plan").plan;
    ok(c, "ROLLBACK").await;
    p
}

/// Import `v` in its own transaction, bound to `expect` and `accept`; commit on success, roll back on refusal.
async fn import_of(
    c: &mut PgConnection,
    v: &Value,
    expect: Option<&str>,
    accept: usize,
) -> Result<SeedReport, StoreError> {
    ok(c, "BEGIN").await;
    let mut report = SeedReport::default();
    let sha = sha_of(v);
    let opts = ImportOptions { seed_sha256: &sha, expect, accept_conflicts: accept };
    match import(c, &seed_of(v.clone()), &opts, "system:seed", &mut report).await {
        Ok(_) => {
            ok(c, "COMMIT").await;
            Ok(report)
        }
        Err(e) => {
            ok(c, "ROLLBACK").await;
            Err(e)
        }
    }
}

/// Plan `v`, then import exactly that plan (accepting its conflicts): what an operator does after review.
async fn plan_and_import(c: &mut PgConnection, v: &Value) -> SeedReport {
    let p = plan_of(c, v).await;
    import_of(c, v, Some(&p.digest), p.conflicts).await.expect("import of the reviewed plan")
}

/// Every roadmap row with its `updated_at`, and the number of audit entries, as one comparable value.
async fn fingerprint(c: &mut PgConnection) -> (Vec<(String, String)>, i64) {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT key, updated_at::text FROM hub.roadmap_phases
          UNION ALL SELECT key, updated_at::text FROM hub.roadmap_items
          UNION ALL SELECT key, updated_at::text FROM hub.tasks ORDER BY 1",
    )
    .fetch_all(&mut *c)
    .await
    .expect("rows");
    let audit: i64 = sqlx::query_scalar("SELECT count(*) FROM hub.audit_log").fetch_one(&mut *c).await.expect("audit");
    (rows, audit)
}

/// The plan runs in a transaction PostgreSQL holds read-only: a write in it fails, and a plan leaves every row,
/// every audit entry and every identity sequence as they were.
#[tokio::test]
async fn a_plan_writes_nothing() {
    let db = require_db!();
    let mut w = db.conn(&db.writer).await;
    import_of(&mut w, &raw(), None, 0).await.expect("first import");
    let mut changed = raw();
    changed["items"][0]["status"] = json!("done");
    let mut owner = db.conn(&db.owner).await;
    /// The identity sequences' positions (only the owner may read them).
    async fn sequences(c: &mut PgConnection) -> Vec<i64> {
        sqlx::query_scalar(
            "SELECT last_value FROM hub.roadmap_phases_id_seq UNION ALL SELECT last_value FROM hub.roadmap_items_id_seq
              UNION ALL SELECT last_value FROM hub.tasks_id_seq UNION ALL SELECT last_value FROM hub.audit_log_id_seq",
        )
        .fetch_all(c)
        .await
        .expect("sequences")
    }
    let before = (fingerprint(&mut w).await, sequences(&mut owner).await);
    ok(&mut w, "BEGIN").await;
    set_read_only(&mut w).await.expect("read only");
    let read_only: String = sqlx::query_scalar("SHOW transaction_read_only").fetch_one(&mut w).await.expect("show");
    assert_eq!(read_only, "on");
    let p = plan(&mut w, &seed_of(changed.clone()), &sha_of(&changed)).await.expect("plan").plan;
    assert_eq!(p.changes.len(), 1);
    // PostgreSQL itself refuses a write in this transaction (SQLSTATE 25006, read_only_sql_transaction).
    let refused = w
        .execute(AssertSqlSafe("UPDATE hub.roadmap_items SET status = 'done'".to_owned()))
        .await
        .expect_err("a write must fail");
    assert_eq!(refused.as_database_error().and_then(|d| d.code()).as_deref(), Some("25006"));
    ok(&mut w, "ROLLBACK").await;
    assert_eq!((fingerprint(&mut w).await, sequences(&mut owner).await), before);
}

/// An import binds to the reviewed plan: a console edit between plan and import makes it refuse and write nothing, a
/// re-planned import goes through, and an import without a plan is refused once the hub holds a roadmap.
#[tokio::test]
async fn an_import_applies_only_the_reviewed_plan() {
    let db = require_db!();
    let mut w = db.conn(&db.writer).await;
    // The first import into an empty hub needs no plan (the rebuild's import).
    let first = import_of(&mut w, &raw(), None, 0).await.expect("first import");
    assert_eq!((first.phases, first.items, first.tasks), (2, 2, 2));
    let mut next = raw();
    next["items"][0]["public_title"] = json!("Shown, renamed");
    // Without a reviewed plan, a hub that holds a roadmap refuses.
    let err = import_of(&mut w, &next, None, 0).await.expect_err("no plan named");
    assert!(err.to_string().contains("--plan"), "{err}");
    let reviewed = plan_of(&mut w, &next).await;
    assert_eq!(reviewed.class, seed_plan::Class::C2);
    // A console edit after the review changes the state the plan was made from.
    ok(&mut w, "UPDATE hub.roadmap_items SET internal_description = 'console note' WHERE key = 'hidden'").await;
    let before = fingerprint(&mut w).await;
    let err = import_of(&mut w, &next, Some(&reviewed.digest), 0).await.expect_err("stale plan");
    assert!(err.to_string().contains(reviewed.code()), "{err}");
    assert_eq!(fingerprint(&mut w).await, before, "a refused import writes nothing");
    // Planned again, the import names the new plan and applies it.
    let again = plan_of(&mut w, &next).await;
    assert_ne!(again.digest, reviewed.digest);
    import_of(&mut w, &next, Some(&again.digest), again.conflicts).await.expect("re-planned import");
    let title: Option<String> = sqlx::query_scalar("SELECT public_title FROM hub.roadmap_items WHERE key = 'shown'")
        .fetch_one(&mut w)
        .await
        .expect("title");
    assert_eq!(title.as_deref(), Some("Shown, renamed"));
}

/// Importing the same seed again changes nothing: the plan is empty, no row's `updated_at` moves, no audit entry is
/// written, and the public roadmap (what the snapshot signs) is byte-equal.
#[tokio::test]
async fn a_repeated_import_is_a_no_op() {
    let db = require_db!();
    let mut w = db.conn(&db.writer).await;
    import_of(&mut w, &raw(), None, 0).await.expect("first import");
    let mut r = db.conn(&db.readonly).await;
    let public_before =
        serde_json::to_string(&public::roadmap(&mut r, Audience::Human).await.expect("roadmap")).expect("json");
    let before = fingerprint(&mut w).await;
    let p = plan_of(&mut w, &raw()).await;
    assert!(p.is_empty(), "{}", seed_plan::render(&p));
    let report = import_of(&mut w, &raw(), Some(&p.digest), 0).await.expect("no-op import");
    assert_eq!((report.phases, report.items, report.tasks, report.rebaselined), (0, 0, 0, 0));
    assert_eq!(fingerprint(&mut w).await, before);
    let public_after =
        serde_json::to_string(&public::roadmap(&mut r, Audience::Human).await.expect("roadmap")).expect("json");
    assert_eq!(public_after, public_before);
}

/// Each import writes one audit entry per row it writes, with the row before and after; the next plan compares the
/// live row with that entry, so a console edit is a conflict and is refused unless accepted by count.
#[tokio::test]
async fn console_edits_are_conflicts_refused_unless_accepted_by_count() {
    let db = require_db!();
    let mut w = db.conn(&db.writer).await;
    import_of(&mut w, &raw(), None, 0).await.expect("first import");
    let per_row: i64 =
        sqlx::query_scalar("SELECT count(*) FROM hub.audit_log WHERE action LIKE 'seed.%' AND action <> 'seed.import'")
            .fetch_one(&mut w)
            .await
            .expect("count");
    assert_eq!(per_row, 6, "two phases, two items, two tasks");
    // The console moves t1 to in_progress (as the admin API would, with its own audit entry).
    ok(&mut w, "UPDATE hub.tasks SET status = 'in_progress' WHERE key = 't1'").await;
    ok(
        &mut w,
        "INSERT INTO hub.audit_log (actor_subject, action, entity_type, entity_id)
                SELECT 'user:op', 'task.transition', 'task', id::text FROM hub.tasks WHERE key = 't1'",
    )
    .await;
    // The same seed would put `planned` back: one conflict, class at least C2.
    let p = plan_of(&mut w, &raw()).await;
    assert_eq!(p.conflicts, 1);
    assert_eq!(p.class, seed_plan::Class::C2);
    let err = import_of(&mut w, &raw(), Some(&p.digest), 0).await.expect_err("conflict not accepted");
    assert!(err.to_string().contains("--accept-conflicts 1"), "{err}");
    // Accepted by its count, the seed's value wins and the next plan is empty.
    let report = import_of(&mut w, &raw(), Some(&p.digest), 1).await.expect("accepted");
    assert_eq!((report.tasks, report.conflicts_replaced), (1, 1));
    assert!(plan_of(&mut w, &raw()).await.is_empty());
    // A seed that adopts the console's value has no conflict and nothing to change.
    ok(&mut w, "UPDATE hub.tasks SET status = 'in_progress' WHERE key = 't1'").await;
    let mut adopted = raw();
    adopted["tasks"][0]["status"] = json!("in_progress");
    let p = plan_of(&mut w, &adopted).await;
    assert!(p.is_empty(), "{}", seed_plan::render(&p));
    // The import renews t1's record (the seed now agrees with the console), so the next change to it is not a conflict.
    let report = import_of(&mut w, &adopted, Some(&p.digest), 0).await.expect("rebaseline");
    assert_eq!(report.rebaselined, 1);
    adopted["tasks"][0]["title"] = json!("Do it well");
    assert_eq!(plan_of(&mut w, &adopted).await.conflicts, 0);
}

/// The plan's visibility rule (`seed_plan::audiences`) equals the public views for every combination of an item's
/// flags and its phase's flags.
#[tokio::test]
async fn the_plans_public_projection_equals_the_views() {
    let db = require_db!();
    let mut w = db.conn(&db.writer).await;
    let flags = [(false, false), (true, false), (false, true), (true, true)];
    let mut phases = Vec::new();
    let mut items = Vec::new();
    for (n, (ph, pb)) in flags.iter().enumerate() {
        for (m, (ih, ib)) in flags.iter().enumerate() {
            let phase = format!("p{n}{m}");
            phases.push(json!({"key": phase, "order": n * 4 + m + 1, "internal_name": "x", "internal_description": "",
                "public_name": "x", "public_description": "", "visible_human": ph, "visible_bot": pb}));
            items.push(json!({"key": format!("i{n}{m}"), "phase": phase, "type": "engineering", "internal_title": "x",
                "internal_description": "", "public_title": "x", "public_description": "x", "visible_human": ih, "visible_bot": ib, "status": "planned"}));
        }
    }
    let v = json!({"schema_version": 1, "phases": phases, "items": items, "tasks": []});
    import_of(&mut w, &v, None, 0).await.expect("import");
    let live = crate::repo::seed::read_live(&mut w).await.expect("live");
    let mut r = db.conn(&db.readonly).await;
    for (kind, view, join) in [
        (Kind::Phase, "public.public_v1_phases", "hub.roadmap_phases"),
        (Kind::Item, "public.public_v1_items", "hub.roadmap_items"),
    ] {
        for key in live.roadmap.rows(kind).keys() {
            // The view, joined to its table by the public id (the read-only role reads views only, so the writer joins).
            let shown: Option<(bool, bool)> = sqlx::query_as(AssertSqlSafe(format!(
                "SELECT v.visible_human, v.visible_bot FROM {view} v JOIN {join} t ON t.public_id = v.public_id WHERE t.key = $1"
            )))
            .bind(key)
            .fetch_optional(&mut w)
            .await
            .expect("view");
            let mut expected = std::collections::BTreeSet::new();
            if let Some((h, b)) = shown {
                if h {
                    expected.insert("people");
                }
                if b {
                    expected.insert("bots");
                }
            }
            assert_eq!(seed_plan::audiences(&live.roadmap, kind, key), expected, "{kind:?} {key}");
        }
    }
    // The read-only role sees the same rows through the views.
    let n: i64 =
        sqlx::query_scalar("SELECT count(*) FROM public.public_v1_items").fetch_one(&mut r).await.expect("count");
    let visible =
        live.roadmap.items.keys().filter(|k| !seed_plan::audiences(&live.roadmap, Kind::Item, k).is_empty()).count();
    assert_eq!(usize::try_from(n).expect("count"), visible);
}

/// A re-import keeps a recurring task's review date unless its interval changes, and leaves a task whose only change
/// is a dependency without rewriting the task row.
#[tokio::test]
async fn a_reimport_keeps_review_dates_and_writes_relations_alone() {
    let db = require_db!();
    let mut w = db.conn(&db.writer).await;
    import_of(&mut w, &raw(), None, 0).await.expect("first import");
    ok(&mut w, "UPDATE hub.tasks SET next_review_at = '2030-01-01T00:00:00Z' WHERE key = 't1'").await;
    /// t1's next review date as text.
    async fn review(c: &mut PgConnection) -> String {
        sqlx::query_scalar("SELECT next_review_at::text FROM hub.tasks WHERE key = 't1'")
            .fetch_one(c)
            .await
            .expect("review")
    }
    let kept = review(&mut w).await;
    let mut v = raw();
    v["tasks"][0]["title"] = json!("Do it now");
    plan_and_import(&mut w, &v).await;
    assert_eq!(review(&mut w).await, kept, "a re-import must not postpone the review");
    v["tasks"][0]["review_interval_days"] = json!(30);
    plan_and_import(&mut w, &v).await;
    assert_ne!(review(&mut w).await, kept, "a new interval sets a new date");
    // Only t2's dependency goes: the task row keeps its updated_at, the dependency is gone.
    let t2_before: String = sqlx::query_scalar("SELECT updated_at::text FROM hub.tasks WHERE key = 't2'")
        .fetch_one(&mut w)
        .await
        .expect("t2");
    v["tasks"][1]["depends_on"] = json!([]);
    let report = plan_and_import(&mut w, &v).await;
    assert_eq!(report.tasks, 1);
    let t2_after: String = sqlx::query_scalar("SELECT updated_at::text FROM hub.tasks WHERE key = 't2'")
        .fetch_one(&mut w)
        .await
        .expect("t2");
    assert_eq!(t2_after, t2_before);
    let deps: i64 =
        sqlx::query_scalar("SELECT count(*) FROM hub.task_dependencies").fetch_one(&mut w).await.expect("deps");
    assert_eq!(deps, 0);
}
