//! Desktop drafts share the tasks table. Engine submission atomically adopts their stable IDs.
//! Credentials never enter the serialized request. Each runnable request is durable before
//! admission. Late writes cannot overwrite an executing task or revive a terminal one.
use crate::{
    model::{Phase, Queue},
    runtime::JobRequest,
};
use smartzip_config::{ResolvedConfig, StateMode};
use std::{collections::HashMap, path::PathBuf, sync::mpsc};

const DRAFT_VERSION: u32 = 2;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Draft {
    version: u32,
    request: JobRequest,
}
#[derive(Clone)]
struct Write {
    id: String,
    path: PathBuf,
    snapshot: String,
    position: i64,
    status: &'static str,
    request_revision: u64,
    output: Option<String>,
}
type Signature = (u64, i64, &'static str);
impl Write {
    fn signature(&self) -> Signature {
        (self.request_revision, self.position, self.status)
    }
}
struct Tracked {
    write: Write,
    sent: Option<Signature>,
    saved: Option<Signature>,
}
pub struct QueueStore {
    tx: mpsc::Sender<Write>,
    rx: mpsc::Receiver<(String, Signature, Result<(), String>)>,
    tracked: HashMap<String, Tracked>,
    pending: usize,
    pub error: Option<String>,
}
impl Default for QueueStore {
    fn default() -> Self {
        let (tx, receiver) = mpsc::channel::<Write>();
        let (sender, rx) = mpsc::channel();
        std::thread::spawn(move || {
            while let Ok(write) = receiver.recv() {
                let result = save(&write);
                let _ = sender.send((write.id.clone(), write.signature(), result));
            }
        });
        Self {
            tx,
            rx,
            tracked: HashMap::new(),
            pending: 0,
            error: None,
        }
    }
}
impl QueueStore {
    pub fn idle(&self) -> bool {
        self.pending == 0
    }
    pub fn settled(&self) -> bool {
        self.pending == 0 && self.error.is_none()
    }
    pub fn retry(&mut self) {
        self.error = None;
        for t in self.tracked.values_mut() {
            if t.saved != t.sent {
                t.sent = None;
            }
        }
    }
    pub fn sync(&mut self, queue: &mut Queue) {
        while let Ok((id, signature, result)) = self.rx.try_recv() {
            self.pending = self.pending.saturating_sub(1);
            match result {
                Ok(()) => {
                    if let Some(t) = self.tracked.get_mut(&id) {
                        t.saved = Some(signature);
                    }
                }
                Err(e) => self.error = Some(format!("等待队列未能保存：{e}")),
            }
        }
        let mut present = std::collections::HashSet::new();
        for (position, job) in queue.jobs.iter_mut().enumerate() {
            if !job.request.durable() {
                continue;
            }
            let Some(id) = job.request.settings.queued_task_id.clone() else {
                continue;
            };
            present.insert(id.clone());
            if job.phase.active() {
                continue;
            }
            let status = match job.phase {
                Phase::Queued => "queued_gui",
                Phase::Completed => "completed",
                Phase::Partial => "partial",
                Phase::PendingDecision => "pending_decision",
                Phase::Failed => "failed",
                _ => "cancelled",
            };
            job.persisting = false;
            if self.tracked.get(&id).is_some_and(|t| {
                t.write.request_revision == job.request_revision
                    && t.write.position == position as i64
                    && t.write.status == status
            }) {
                let t = &self.tracked[&id];
                job.persisting = job.phase == Phase::Queued && t.saved != Some(t.write.signature());
                continue;
            }
            let Some(config) = job.request.resolved.as_ref() else {
                continue;
            };
            job.persisting = job.phase == Phase::Queued;
            let path = match database_path(config) {
                Ok(Some(p)) => p,
                Ok(None) => {
                    job.persisting = false;
                    continue;
                }
                Err(e) => {
                    self.error = Some(e);
                    continue;
                }
            };
            let snapshot = if job.phase != Phase::Queued {
                String::new()
            } else if let Some(t) = self
                .tracked
                .get(&id)
                .filter(|t| t.write.request_revision == job.request_revision)
            {
                t.write.snapshot.clone()
            } else {
                match serde_json::to_string(&Draft {
                    version: DRAFT_VERSION,
                    request: job.request.clone(),
                }) {
                    Ok(s) => s,
                    Err(e) => {
                        self.error = Some(e.to_string());
                        continue;
                    }
                }
            };
            let write = Write {
                id: id.clone(),
                path,
                snapshot,
                position: position as i64,
                status: status.into(),
                request_revision: job.request_revision,
                output: job
                    .outputs
                    .first()
                    .map(|v| v.to_string_lossy().into_owned()),
            };
            let t = self.tracked.entry(id).or_insert_with(|| Tracked {
                write: write.clone(),
                sent: None,
                saved: None,
            });
            t.write = write;
        }
        for (id, t) in &mut self.tracked {
            if !present.contains(id) && t.write.status == "queued_gui" {
                t.write.status = "cancelled".into();
                t.write.snapshot.clear();
            }
            let signature = t.write.signature();
            if t.sent.as_ref() != Some(&signature) {
                if self.tx.send(t.write.clone()).is_ok() {
                    self.pending += 1;
                    t.sent = Some(signature);
                } else {
                    self.error = Some("等待队列保存线程已退出".into());
                }
            }
        }
    }
}
pub fn database_path(config: &ResolvedConfig) -> Result<Option<PathBuf>, String> {
    let s = &config.values.state;
    if s.mode != StateMode::ReadWrite || !s.history {
        return Ok(None);
    }
    if let Some(path) = &s.database {
        return Ok(Some(path.clone()));
    }
    smartzip_platform::PlatformPaths::try_new()
        .map(|paths| Some(paths.db_path()))
        .map_err(|e| e.to_string())
}
fn profile() -> String {
    crate::preferences::Preferences::path()
        .ok()
        .and_then(|p| std::path::absolute(p).ok())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "desktop".into())
}
fn save(w: &Write) -> Result<(), String> {
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        if let Some(parent) = w.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut db = smartzip_db::SmartZipDb::open(&w.path)?;
        let tx = db.connection_mut().transaction()?;
        if w.status == "queued_gui" {
            let draft: Draft = serde_json::from_str(&w.snapshot)?;
            let inputs = serde_json::to_string(&draft.request.paths)?;
            let changed=tx.execute("INSERT INTO tasks(id,kind,status,started_at,inputs_json,config_snapshot_json,queue_position) VALUES (?1,?2,'queued_gui',?3,?4,?5,?6)
                ON CONFLICT(id) DO UPDATE SET inputs_json=excluded.inputs_json,config_snapshot_json=excluded.config_snapshot_json,queue_position=excluded.queue_position WHERE tasks.status='queued_gui' AND tasks.finished_at IS NULL",
                (&w.id,draft.request.operation.kind(),smartzip_db::timestamp::now_utc_iso8601(),inputs,&w.snapshot,w.position))?;
            if changed != 0 {
                tx.execute("INSERT OR REPLACE INTO desktop_requests(task,profile,request_json,position) VALUES (?1,?2,?3,?4)",
                    (&w.id,profile(),&w.snapshot,w.position))?;
            }
        } else {
            // The engine writes its own terminal facts. Other operations have no
            // engine recorder; attach the output before the terminal trigger.
            tx.execute("INSERT INTO archive_results (task_id,input_path,output_path,status)
                SELECT id,json_extract(inputs_json,'$[0]'),?1,?2 FROM tasks
                WHERE id=?3 AND status='queued_gui' AND json_array_length(inputs_json)>0 AND NOT EXISTS(SELECT 1 FROM archive_results WHERE task_id=?3)",
                (&w.output,w.status,&w.id))?;
            tx.execute(
                "UPDATE tasks SET status=?1,finished_at=?2,output_path=?4,config_snapshot_json=NULL WHERE id=?3 AND status='queued_gui'",
                (w.status, smartzip_db::timestamp::now_utc_iso8601(), &w.id,&w.output),
            )?;
            tx.execute("DELETE FROM desktop_requests WHERE task=?1", [&w.id])?;
        }
        tx.commit()?;
        Ok(())
    })();
    result.map_err(|e| e.to_string())
}
pub fn load(config: &ResolvedConfig) -> Result<Vec<JobRequest>, String> {
    let Some(path) = database_path(config)? else {
        return Ok(vec![]);
    };
    if !path.try_exists().map_err(|e| e.to_string())? {
        return Ok(vec![]);
    }
    restore(&path).map_err(|e| e.to_string())
}

// Upgrade only persisted drafts, never accept old plan fields at runtime.
// Migration and replacing both task snapshots share restore's transaction.
fn decode_draft(snapshot: &str) -> Result<(Draft, bool), Box<dyn std::error::Error>> {
    let mut value: serde_json::Value = serde_json::from_str(snapshot)?;
    let legacy = value["version"] == 1;
    if legacy {
        if let Some(plan) = value
            .pointer_mut("/request/settings/plan")
            .and_then(|p| p.as_object_mut())
        {
            if let Some(here) = plan.remove("here") {
                if plan.contains_key("destination") {
                    return Err("ambiguous destination".into());
                }
                let intent = if here.as_bool().ok_or("invalid destination")? {
                    "merge"
                } else {
                    "parent"
                };
                plan.insert("destination".into(), intent.into());
            }
        }
        value["version"] = DRAFT_VERSION.into();
    }
    let mut draft: Draft = serde_json::from_value(value)?;
    if legacy {
        if let Some(config) = &mut draft.request.resolved {
            if config.values.defaults_version == 1 {
                if config
                    .origins
                    .get("extraction.output.incremental")
                    .is_some_and(|s| s == "defaults-v1")
                {
                    config.values.extraction.output.incremental = smartzip_config::Incremental::Crc;
                    // An explicit setting frozen in an approved plan has no
                    // separate origin; never overwrite that snapshot.
                }
                for origin in config.origins.values_mut().filter(|v| *v == "defaults-v1") {
                    *origin = smartzip_config::DEFAULTS_ORIGIN.into();
                }
                config.values.defaults_version = smartzip_config::DEFAULTS_VERSION;
            }
        }
    }
    Ok((draft, legacy))
}

fn restore(path: &std::path::Path) -> Result<Vec<JobRequest>, Box<dyn std::error::Error>> {
    let mut db = smartzip_db::SmartZipDb::open(path)?;
    let tx = db.connection_mut().transaction()?;
    tx.execute("DELETE FROM desktop_requests WHERE task IN (SELECT id FROM tasks WHERE finished_at IS NOT NULL)",[])?;
    let owner = profile();
    let rows = {
        let mut stmt=tx.prepare(
            "SELECT t.id,coalesce(q.request_json,t.config_snapshot_json),t.status FROM tasks t
             LEFT JOIN desktop_requests q ON t.id=q.task
             WHERE t.finished_at IS NULL AND (q.profile=?1 OR (q.task IS NULL AND t.status='queued_gui'))
             ORDER BY coalesce(q.position,t.queue_position),t.started_at")?;
        let rows = stmt.query_map([&owner], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    let mut requests = vec![];
    for (id, snapshot, status) in rows {
        let (mut draft, migrated) = decode_draft(&snapshot)
            .map_err(|_| format!("保存的队列 {id} 无法读取，原记录未改动"))?;
        if draft.version != DRAFT_VERSION
            || !draft.request.durable()
            || draft.request.settings.queued_task_id.as_ref() != Some(&id)
            || draft.request.paths.is_empty()
        {
            return Err(format!("保存的队列 {id} 版本或身份无效").into());
        }
        if migrated && status == "queued_gui" {
            let updated = serde_json::to_string(&draft)?;
            tx.execute(
                "UPDATE tasks SET config_snapshot_json=?1 WHERE id=?2 AND status='queued_gui'",
                (&updated, &id),
            )?;
            tx.execute(
                "UPDATE desktop_requests SET request_json=?1 WHERE task=?2 AND profile=?3",
                (&updated, &id, &owner),
            )?;
        }
        if status != "queued_gui" {
            // Keep the prior attempt's real events and results. A manually
            // resumed operation starts a new run, never mutates that history.
            tx.execute("UPDATE tasks SET status='interrupted',finished_at=? WHERE id=? AND finished_at IS NULL",
                (smartzip_db::timestamp::now_utc_iso8601(),&id))?;
            tx.execute("DELETE FROM desktop_requests WHERE task=?", [&id])?;
            let new_id = smartzip_core::TaskId::new().to_string();
            draft.request.settings.queued_task_id = Some(new_id.clone());
            let updated = serde_json::to_string(&draft)?;
            let position = requests.len() as i64;
            tx.execute("INSERT INTO tasks(id,kind,status,started_at,inputs_json,config_snapshot_json,queue_position)
              VALUES(?,?,'queued_gui',?,?,?,?)",
              (&new_id,draft.request.operation.kind(),smartzip_db::timestamp::now_utc_iso8601(),serde_json::to_string(&draft.request.paths)?,&updated,position))?;
            tx.execute(
                "INSERT INTO desktop_requests(task,profile,request_json,position) VALUES(?,?,?,?)",
                (&new_id, &owner, &updated, position),
            )?;
        }
        requests.push(draft.request);
    }
    tx.commit()?;
    Ok(requests)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::TaskOperation;
    #[test]
    fn unchanged_drafts_reuse_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let mut resolved = ResolvedConfig::load(None).unwrap();
        resolved.values.state.database = Some(dir.path().join("state.db"));
        let mut queue = Queue::default();
        let id = queue.enqueue_held(JobRequest {
            operation: TaskOperation::Extract,
            paths: vec!["archive.zip".into()],
            settings: Default::default(),
            resolved: Some(resolved),
        });
        let (tx, writes) = mpsc::channel();
        let (ack, rx) = mpsc::channel();
        let mut store = QueueStore {
            tx,
            rx,
            tracked: HashMap::new(),
            pending: 0,
            error: None,
        };
        store.sync(&mut queue);
        let first = writes.try_recv().unwrap();
        let snapshot = store.tracked[&first.id].write.snapshot.as_ptr();
        store.sync(&mut queue);
        assert!(writes.try_recv().is_err());
        assert_eq!(store.tracked[&first.id].write.snapshot.as_ptr(), snapshot);
        queue
            .update_settings(id, |s| s.recursive = Some(false))
            .unwrap();
        store.sync(&mut queue);
        let updated = writes.try_recv().unwrap();
        assert_ne!(first.signature(), updated.signature());
        ack.send((first.id.clone(), first.signature(), Ok(())))
            .unwrap();
        store.sync(&mut queue);
        ack.send((updated.id.clone(), updated.signature(), Ok(())))
            .unwrap();
        store.sync(&mut queue);
        queue
            .update_settings(id, |s| s.recursive = Some(false))
            .unwrap();
        store.sync(&mut queue);
        assert!(writes.try_recv().is_err());
        queue.cancel(id);
        store.sync(&mut queue);
        let cancelled = writes.try_recv().unwrap();
        assert_eq!(cancelled.status, "cancelled");
        assert!(cancelled.snapshot.is_empty());
    }

    #[test]
    fn interrupted_engine_request_is_held_and_isolated_from_terminal_history() {
        let dir = tempfile::tempdir().unwrap();
        let mut resolved = ResolvedConfig::load(None).unwrap();
        let path = dir.path().join("state.db");
        resolved.values.state.database = Some(path.clone());
        let mut queue = Queue::default();
        queue.enqueue(JobRequest {
            operation: TaskOperation::Extract,
            paths: vec!["a.zip".into()],
            settings: Default::default(),
            resolved: Some(resolved.clone()),
        });
        let mut store = QueueStore::default();
        store.sync(&mut queue);
        assert!(queue.jobs[0].persisting);
        let (id, signature, result) = store.rx.recv().unwrap();
        result.unwrap();
        assert_eq!(store.tracked[&id].write.signature(), signature);
        let db = smartzip_db::SmartZipDb::open(&path).unwrap();
        db.connection()
            .execute(
                "UPDATE tasks SET status='running',config_snapshot_json='engine' WHERE id=?",
                [&id],
            )
            .unwrap();
        let mut restored = load(&resolved).unwrap();
        assert_eq!(restored.len(), 1);
        let next = restored.pop().unwrap();
        let retry = next.settings.queued_task_id.clone().unwrap();
        assert_ne!(retry, id);
        let mut queue = Queue::default();
        let key = queue.restore(next);
        assert!(queue.is_held(key));
        assert!(!queue.tick());
        assert_eq!(
            load(&resolved).unwrap()[0].settings.queued_task_id.as_ref(),
            Some(&retry)
        );
        let status: String = db
            .connection()
            .query_row("SELECT status FROM tasks WHERE id=?", [&id], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(status, "interrupted");
        db.connection()
            .execute(
                "UPDATE tasks SET finished_at='2026-12-01',status='completed' WHERE id=?",
                [&retry],
            )
            .unwrap();
        assert!(load(&resolved).unwrap().is_empty());
    }

    #[test]
    fn draft_roundtrip_omits_passwords_and_late_save_preserves_engine_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut resolved = ResolvedConfig::load(None).unwrap();
        resolved.values.state.database = Some(dir.path().join("state.db"));
        let request = JobRequest {
            operation: TaskOperation::Extract,
            paths: vec!["归档 space.zip".into()],
            settings: crate::runtime::TaskSettings {
                queued_task_id: Some("stable-task".into()),
                passwords: vec!["never-persist-this".into()],
                temporary_passwords: true,
                ..Default::default()
            },
            resolved: Some(resolved.clone()),
        };
        let w = Write {
            id: "stable-task".into(),
            path: database_path(&resolved).unwrap().unwrap(),
            snapshot: serde_json::to_string(&Draft {
                version: DRAFT_VERSION,
                request,
            })
            .unwrap(),
            position: 7,
            status: "queued_gui".into(),
            request_revision: 0,
            output: None,
        };
        assert!(!w.snapshot.contains("never-persist-this"));
        save(&w).unwrap();
        let restored = load(&resolved).unwrap();
        assert_eq!(restored.len(), 1);
        assert!(restored[0].settings.passwords.is_empty());
        assert!(restored[0].settings.temporary_passwords);
        let db = smartzip_db::SmartZipDb::open(&w.path).unwrap();
        db.connection().execute("UPDATE tasks SET status='running',config_snapshot_json='engine' WHERE id='stable-task'",[]).unwrap();
        save(&w).unwrap();
        let mut cancelled = w.clone();
        cancelled.status = "cancelled".into();
        save(&cancelled).unwrap();
        assert_eq!(
            db.connection()
                .query_row(
                    "SELECT config_snapshot_json FROM tasks WHERE id='stable-task'",
                    [],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
            "engine"
        );
        assert!(load(&resolved).unwrap().is_empty());
    }
}
