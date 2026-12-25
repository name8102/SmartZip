//! Bounded, parameterized GUI queries. The database can match a password by substring, but returns only masked rows.
use super::*;

#[derive(Clone, Debug, Default)]
pub struct Query {
    pub text: String,
    pub status: String,
    pub offset: usize,
}
pub const PAGE_SIZE: usize = 50;
#[derive(Clone, Debug)]
pub struct Page<T> {
    pub rows: Vec<T>,
    pub has_more: bool,
}
pub use smartzip_db::history::HistoryItem as HistorySummary;
#[derive(Clone, Default)]
pub struct HistoryQuery {
    pub text: String,
    pub status: String,
    pub offset: usize,
    pub local_only: bool,
    pub archives: bool,
}
pub fn history_page(
    options: &LibraryOptions,
    query: &HistoryQuery,
) -> Result<Page<HistorySummary>> {
    let db = database(options, false)?;
    let filter = smartzip_db::history::HistoryFilter {
        text: query.text.trim(),
        status: &query.status,
        local_only: query.local_only,
        archives: query.archives,
    };
    let mut rows = smartzip_db::history::HistoryRepository::new(db.connection())
        .search(filter, PAGE_SIZE + 1, query.offset)
        .map_err(|e| e.to_string())?;
    let has_more = rows.len() > PAGE_SIZE;
    rows.truncate(PAGE_SIZE);
    Ok(Page { rows, has_more })
}

pub struct HistoryInspection {
    pub input_available: Option<bool>,
    pub output_available: Option<bool>,
    pub detail: Option<std::sync::Arc<TaskDetail>>,
}

pub fn inspect_history(
    options: &LibraryOptions,
    item: HistorySummary,
) -> Result<HistoryInspection> {
    // A historical path is not a capability. Only inspect absolute local paths;
    // even probing a remote label could block on a mount or disclose its existence.
    let available = |p: Option<&str>| {
        p.map(Path::new)
            .filter(|p| item.entry.local && p.is_absolute())
            .map(Path::exists)
    };
    let task = item.local_task.filter(|_| item.entry.local);
    Ok(HistoryInspection {
        input_available: available(item.entry.input_path.as_deref()),
        output_available: available(item.entry.output_path.as_deref()),
        detail: task
            .map(|id| load_task_detail(options, &id).map(std::sync::Arc::new))
            .transpose()?,
    })
}

#[derive(Debug)]
pub struct PasswordPage {
    pub rows: Vec<PasswordSummary>,
    pub count: usize,
    pub sync: String,
}
pub(crate) fn sync_summary(db: &SmartZipDb) -> Result<String> {
    let status = smartzip_db::library::status(db.connection())
        .map_err(|_| "无法读取同步状态".to_string())?;
    if status["role"].is_null() {
        return Ok("本机密码库 · 未配置 FileFlux 同步".into());
    }
    let state = if status["online"] == true {
        "同步正常"
    } else {
        "等待 FileFlux 连接"
    };
    let time = status["last_sync_at"]
        .as_str()
        .map(|s| format!(" · 最近同步 {s} UTC"))
        .unwrap_or_default();
    Ok(format!("{state} · {} 项待发送{time}", status["pending"]))
}

pub fn password_page(options: &LibraryOptions, query: &Query) -> Result<PasswordPage> {
    let db = database(options, false)?;
    let filter="WHERE (?1='' OR (?1='enabled' AND disabled=0) OR (?1='disabled' AND disabled=1) OR (?1='pinned' AND pinned=1))
         AND (?2='' OR instr(lower(value),lower(?2))>0 OR instr(lower(source),lower(?2))>0 OR CAST(id AS TEXT)=?2)";
    let count = db
        .connection()
        .query_row(
            &format!("SELECT count(*) FROM passwords {filter}"),
            (&query.status, &query.text),
            |row| row.get::<_, i64>(0).map(|n| n as usize),
        )
        .map_err(|_| "无法读取密码库".to_owned())?;
    let mut statement = db.connection().prepare(
        &format!("SELECT id,source,pinned,disabled,success_count,last_success_at,
            (SELECT count(*) FROM archive_passwords WHERE password_id=passwords.id) FROM passwords {filter}
         ORDER BY pinned DESC,success_count DESC,COALESCE(last_success_at,'') DESC,id ASC LIMIT ?3 OFFSET ?4")
    ).map_err(|_| "无法读取密码库".to_owned())?;
    let rows = statement
        .query_map(
            (
                &query.status,
                &query.text,
                PAGE_SIZE as i64,
                query.offset.min(i64::MAX as usize) as i64,
            ),
            |row| {
                Ok(PasswordSummary {
                    id: row.get(0)?,
                    masked: "••••••••",
                    source: row.get(1)?,
                    pinned: row.get(2)?,
                    disabled: row.get(3)?,
                    success_count: row.get(4)?,
                    last_success_at: row.get(5)?,
                    archives: row.get(6)?,
                })
            },
        )
        .map_err(|_| "无法读取密码库".to_owned())?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|_| "无法读取密码库".to_owned())?;
    Ok(PasswordPage {
        rows,
        count,
        sync: sync_summary(&db)?,
    })
}

#[derive(Clone, Copy)]
pub enum PasswordAction {
    Pin(bool),
    Enable(bool),
    Cleanup,
    Delete,
}
pub fn change_passwords(
    options: &LibraryOptions,
    ids: &[i64],
    action: PasswordAction,
) -> Result<String> {
    let db = database(options, true)?;
    let transaction = db
        .connection()
        .unchecked_transaction()
        .map_err(|_| "无法修改密码库".to_owned())?;
    let mut updated = 0;
    for id in ids {
        updated += match action {
            PasswordAction::Pin(value) => transaction.execute(
                "UPDATE passwords SET pinned=?1,updated_at=CURRENT_TIMESTAMP WHERE id=?2",
                (value, id),
            ),
            PasswordAction::Enable(value) => transaction.execute(
                "UPDATE passwords SET disabled=?1,updated_at=CURRENT_TIMESTAMP WHERE id=?2",
                (!value, id),
            ),
            PasswordAction::Cleanup => transaction.execute("UPDATE passwords SET disabled=1,updated_at=CURRENT_TIMESTAMP WHERE id=?1 AND pinned=0", [id]),
            PasswordAction::Delete => {
                transaction.execute("DELETE FROM passwords WHERE id=?1", [id])
            }
        }
        .map_err(|_| "密码修改失败，本次操作已回滚".to_owned())?;
    }
    transaction
        .commit()
        .map_err(|_| "密码修改提交失败".to_owned())?;
    Ok(format!("已更新 {updated} 条密码记录"))
}

pub fn export_diagnostics(detail: &TaskDetail, path: &Path) -> Result<()> {
    // Do not export opaque JSON, association IDs or message text from old
    // databases. A diagnostic only needs the stage, paths and outcome.
    let files: Vec<_> = detail
        .files
        .iter()
        .map(|f| {
            serde_json::json!({
                "input":f.input_path,"output":f.output_path,"status":f.status,"size":f.file_size,
                "encoding":f.encoding,"corrected":f.encoding_corrected,
            })
        })
        .collect();
    let events: Vec<_> = detail
        .events
        .iter()
        .map(|e| {
            serde_json::json!({
                "level":e.level,"event":e.event_type,"at":e.created_at,
            })
        })
        .collect();
    let value = serde_json::json!({"task":detail.task,"files":files,"events":events});
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    file.write_all(
        serde_json::to_string_pretty(&value)
            .map_err(|e| e.to_string())?
            .as_bytes(),
    )
    .map_err(|e| e.to_string())?;
    file.as_file().sync_all().map_err(|e| e.to_string())?;
    file.persist_noclobber(path)
        .map_err(|_| "目标已存在或不可写，请选择新文件".to_owned())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pages_search_entire_database_and_preserve_disabled_passwords() {
        let root = tempfile::tempdir().unwrap();
        let options = super::super::tests::options(root.path(), "read-write");
        for n in 0..61 {
            add_password(
                &options,
                &format!("secret-{n}"),
                if n == 60 { "unique-source" } else { "manual" },
                false,
            )
            .unwrap();
        }
        let first = password_page(&options, &Query::default()).unwrap();
        assert_eq!(first.rows.len(), PAGE_SIZE);
        assert_eq!(first.count, 61);
        let second = password_page(
            &options,
            &Query {
                offset: PAGE_SIZE,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(second.rows.len(), 11);
        assert_eq!(second.count, 61);
        let found = password_page(
            &options,
            &Query {
                text: "unique-source".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(found.rows.len(), 1);
        let by_value = password_page(
            &options,
            &Query {
                text: "secret-60".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(by_value.rows[0].id, found.rows[0].id);
        assert!(by_value.sync.contains("本机密码库"));
        assert!(!format!("{found:?}").contains("secret-60"));
        change_passwords(&options, &[found.rows[0].id], PasswordAction::Enable(false)).unwrap();
        let disabled = password_page(
            &options,
            &Query {
                status: "disabled".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(disabled.rows.len(), 1);
        change_passwords(&options, &[found.rows[0].id], PasswordAction::Enable(true)).unwrap();
        assert!(password_page(
            &options,
            &Query {
                status: "disabled".into(),
                ..Default::default()
            }
        )
        .unwrap()
        .rows
        .is_empty());
        assert!(password_page(
            &options,
            &Query {
                text: "' OR 1=1 --".into(),
                ..Default::default()
            }
        )
        .unwrap()
        .rows
        .is_empty());
    }
}
