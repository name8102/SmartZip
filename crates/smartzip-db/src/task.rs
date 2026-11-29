//! Persistence for the `tasks` history table (v3, slim).
//!
//! A task is one operation the user invoked (`extract` / `detect` / `test` /
//! `compress`). The row is created when the operation starts and updated with
//! a terminal `status` and `finished_at` when it ends. Per-file detail lives
//! in `file_extractions`; this table is a thin operation-level parent whose
//! `status` is a denormalized cache so the history list's first screen need
//! not aggregate the log per row. The engine wires this up through a recorder
//! trait; callers treat repo errors as non-fatal and surface them as warnings
//! rather than aborting extraction.

use crate::Result;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

/// Terminal status recorded when a task finishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskStatus {
    Running,
    Completed,
    Partial,
    Failed,
    Cancelled,
    PendingDecision,
}

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Partial => "partial",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::PendingDecision => "pending_decision",
        }
    }
}

/// Row inserted at task start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTask<'a> {
    pub id: &'a str,
    pub kind: &'a str,
    pub output_path: Option<&'a str>,
    pub started_at: &'a str,
}

/// Fields updated when a task finishes. Only `Some` fields are written.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TaskFinish<'a> {
    pub status: Option<TaskStatus>,
    pub finished_at: Option<&'a str>,
    pub output_path: Option<&'a str>,
}

/// Full row shape returned by list/find queries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub id: String,
    pub kind: String,
    pub status: String,
    pub output_path: Option<String>,
    pub started_at: String,
    pub finished_at: Option<String>,
}

pub struct TaskRepository<'a> {
    conn: &'a Connection,
}

impl<'a> TaskRepository<'a> {
    pub fn new(conn: &'a Connection) -> Self {
        Self { conn }
    }

    /// Insert a fresh task row in the `running` state.
    pub fn insert(&self, new_task: NewTask<'_>) -> Result<()> {
        self.conn.execute(
            r#"
            INSERT INTO tasks(id, kind, status, output_path, started_at)
            VALUES (?1, ?2, ?3, ?4, ?5)
            ON CONFLICT(id) DO UPDATE SET status=excluded.status, started_at=excluded.started_at,
                output_path=excluded.output_path, config_snapshot_json=NULL, queue_position=NULL
            WHERE tasks.status='queued_gui' AND tasks.finished_at IS NULL
            "#,
            params![
                new_task.id,
                new_task.kind,
                TaskStatus::Running.as_str(),
                new_task.output_path,
                new_task.started_at,
            ],
        )?;
        Ok(())
    }

    /// Update the fields recorded at task completion.
    ///
    /// Only fields set to `Some` are touched; the rest keep their prior value.
    pub fn finish(&self, id: &str, finish: TaskFinish<'_>) -> Result<()> {
        if finish == TaskFinish::default() {
            return Ok(());
        }
        self.conn.execute(
            "UPDATE tasks SET status = COALESCE(?1, status),
                finished_at = COALESCE(?2, finished_at),
                output_path = COALESCE(?3, output_path) WHERE id = ?4",
            params![
                finish.status.map(TaskStatus::as_str),
                finish.finished_at,
                finish.output_path,
                id,
            ],
        )?;
        Ok(())
    }

    /// Return the most recent tasks, newest first.
    pub fn recent(&self, limit: usize) -> Result<Vec<TaskRecord>> {
        let mut stmt = self.conn.prepare(
            r#"
            SELECT id, kind, status, output_path, started_at, finished_at
            FROM tasks
            ORDER BY started_at DESC, id DESC
            LIMIT ?1
            "#,
        )?;
        let rows = stmt.query_map(params![limit as i64], map_task_record)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn find_by_id(&self, id: &str) -> Result<Option<TaskRecord>> {
        self.conn
            .query_row(
                r#"
                SELECT id, kind, status, output_path, started_at, finished_at
                FROM tasks
                WHERE id = ?1
                "#,
                params![id],
                map_task_record,
            )
            .optional()
            .map_err(Into::into)
    }
}

fn map_task_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<TaskRecord> {
    Ok(TaskRecord {
        id: row.get(0)?,
        kind: row.get(1)?,
        status: row.get(2)?,
        output_path: row.get(3)?,
        started_at: row.get(4)?,
        finished_at: row.get(5)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SmartZipDb;

    fn open() -> SmartZipDb {
        SmartZipDb::in_memory().unwrap()
    }

    #[test]
    fn insert_and_find_task() {
        let db = open();
        let repo = TaskRepository::new(db.connection());
        repo.insert(NewTask {
            id: "task-1",
            kind: "extract",
            output_path: Some("/tmp/out"),
            started_at: "2026-07-02T00:00:00Z",
        })
        .unwrap();

        let record = repo.find_by_id("task-1").unwrap().unwrap();
        assert_eq!(record.status, "running");
        assert_eq!(record.kind, "extract");
        assert_eq!(record.output_path.as_deref(), Some("/tmp/out"));
    }

    #[test]
    fn finish_updates_only_supplied_fields() {
        let db = open();
        let repo = TaskRepository::new(db.connection());
        repo.insert(NewTask {
            id: "task-2",
            kind: "extract",
            output_path: None,
            started_at: "2026-07-02T00:00:00Z",
        })
        .unwrap();

        repo.finish(
            "task-2",
            TaskFinish {
                status: Some(TaskStatus::Completed),
                finished_at: Some("2026-07-02T00:00:05Z"),
                ..TaskFinish::default()
            },
        )
        .unwrap();

        let record = repo.find_by_id("task-2").unwrap().unwrap();
        assert_eq!(record.status, "completed");
        assert_eq!(record.finished_at.as_deref(), Some("2026-07-02T00:00:05Z"));
        assert!(record.output_path.is_none());

        repo.finish(
            "task-2",
            TaskFinish {
                output_path: Some("/tmp/out"),
                ..TaskFinish::default()
            },
        )
        .unwrap();
        repo.finish("task-2", TaskFinish::default()).unwrap();
        let record = repo.find_by_id("task-2").unwrap().unwrap();
        assert_eq!(record.status, "completed");
        assert_eq!(record.finished_at.as_deref(), Some("2026-07-02T00:00:05Z"));
        assert_eq!(record.output_path.as_deref(), Some("/tmp/out"));
    }

    #[test]
    fn recent_returns_newest_first() {
        let db = open();
        let repo = TaskRepository::new(db.connection());
        for (id, started_at) in [
            ("task-a", "2026-07-01T00:00:00Z"),
            ("task-b", "2026-07-02T00:00:00Z"),
            ("task-c", "2026-06-30T00:00:00Z"),
        ] {
            repo.insert(NewTask {
                id,
                kind: "extract",
                output_path: None,
                started_at,
            })
            .unwrap();
        }
        let recent = repo.recent(10).unwrap();
        assert_eq!(recent[0].id, "task-b");
        assert_eq!(recent[1].id, "task-a");
        assert_eq!(recent[2].id, "task-c");
    }
}
