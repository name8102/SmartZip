use crate::Result;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasswordRecord {
    pub id: i64,
    pub value: String,
    pub source: String,
    pub pinned: bool,
    pub disabled: bool,
    pub success_count: i64,
    pub last_success_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPassword<'a> {
    pub value: &'a str,
    pub source: &'a str,
    pub pinned: bool,
}

const UPSERT_PASSWORD: &str = r#"
            INSERT INTO passwords(value, source, pinned)
            VALUES (?1, ?2, ?3)
            ON CONFLICT(value) DO UPDATE SET
                source = excluded.source,
                pinned = passwords.pinned OR excluded.pinned,
                disabled = 0,
                updated_at = CURRENT_TIMESTAMP
            "#;

pub struct PasswordRepository<'a> {
    conn: &'a Connection,
}

impl<'a> PasswordRepository<'a> {
    pub fn new(conn: &'a Connection) -> Self {
        Self { conn }
    }

    pub fn upsert(&self, input: NewPassword<'_>) -> Result<i64> {
        Ok(self.conn.query_row(
            &format!("{UPSERT_PASSWORD} RETURNING id"),
            params![input.value, input.source, input.pinned as i64],
            |row| row.get(0),
        )?)
    }

    /// Private sibling + no replacement: exporting must never truncate an
    /// existing file, including the live database or a symlink to it.
    pub fn export_lines(&self, path: &std::path::Path) -> Result<usize> {
        use std::io::{BufWriter, Write};
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(std::path::Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        let mut count = 0;
        {
            let mut out = BufWriter::new(file.as_file_mut());
            let mut stmt = self.conn.prepare(
                "SELECT value FROM passwords WHERE disabled=0
                ORDER BY pinned DESC,success_count DESC,coalesce(last_success_at,'') DESC,id",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let value: String = row.get(0)?;
                if value.contains(['\r', '\n']) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "a multiline value cannot be exported as one line",
                    )
                    .into());
                }
                writeln!(out, "{value}")?;
                count += 1;
            }
            out.flush()?;
        }
        file.as_file().sync_all()?;
        file.persist_noclobber(path).map_err(|e| e.error)?;
        Ok(count)
    }

    /// Import nonempty UTF-8 lines without trimming significant whitespace atomically, counting duplicates as input rows.
    pub fn import_lines(&self, reader: impl std::io::BufRead, source: &str) -> Result<u64> {
        Ok(self.import_summary(reader, source)?.0)
    }

    /// Report both nonempty input lines and newly inserted unique entries in
    /// the same transaction, even if a sync arrives during an import.
    pub fn import_summary(
        &self,
        reader: impl std::io::BufRead,
        source: &str,
    ) -> Result<(u64, u64)> {
        let tx = self.conn.unchecked_transaction()?;
        let before: i64 = tx.query_row("SELECT count(*) FROM passwords", [], |r| r.get(0))?;
        let mut count = 0;
        {
            let mut statement = tx.prepare(UPSERT_PASSWORD)?;
            for (index, line) in reader.lines().enumerate() {
                let line = line?;
                let value = if index == 0 {
                    line.strip_prefix('\u{feff}').unwrap_or(&line)
                } else {
                    line.as_str()
                };
                if value.len() > 16384 || value.contains(['\0', '\r']) || source.len() > 512 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("invalid library data at line {}", index + 1),
                    )
                    .into());
                }
                if !value.is_empty() {
                    statement.execute(params![value, source, false])?;
                    count += 1;
                }
            }
        }
        let after: i64 = tx.query_row("SELECT count(*) FROM passwords", [], |r| r.get(0))?;
        tx.commit()?;
        Ok((count, after.saturating_sub(before) as u64))
    }

    pub fn disable_many(&self, ids: &[i64]) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut statement = tx.prepare(
                "UPDATE passwords SET disabled = 1, updated_at = CURRENT_TIMESTAMP WHERE id = ?1",
            )?;
            for id in ids {
                statement.execute(params![id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_by_value(&self, value: &str) -> Result<Option<PasswordRecord>> {
        self.conn
            .query_row(
                "SELECT id, value, source, pinned, disabled, success_count, last_success_at FROM passwords WHERE value = ?1",
                params![value],
                map_password_record,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn get_by_id(&self, id: i64) -> Result<Option<PasswordRecord>> {
        self.conn
            .query_row(
                "SELECT id, value, source, pinned, disabled, success_count, last_success_at FROM passwords WHERE id = ?1",
                params![id],
                map_password_record,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn ranked_candidates(&self, limit: usize) -> Result<Vec<PasswordRecord>> {
        let mut stmt = self.conn.prepare(
            r#"
            SELECT id, value, source, pinned, disabled, success_count, last_success_at
            FROM passwords
            WHERE disabled = 0
            ORDER BY pinned DESC,
                     success_count DESC,
                     COALESCE(last_success_at, '') DESC,
                     id ASC
            LIMIT ?1
            "#,
        )?;
        let sql_limit = if limit == 0 { -1 } else { limit as i64 };
        let rows = stmt.query_map(params![sql_limit], map_password_record)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn record_success(&self, id: i64) -> Result<()> {
        self.conn.execute(
            r#"
            UPDATE passwords
            SET success_count = success_count + 1,
                last_success_at = CURRENT_TIMESTAMP,
                updated_at = CURRENT_TIMESTAMP
            WHERE id = ?1
            "#,
            params![id],
        )?;
        Ok(())
    }

    pub fn disable(&self, id: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE passwords SET disabled = 1, updated_at = CURRENT_TIMESTAMP WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    pub fn delete(&self, id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM passwords WHERE id = ?1", params![id])?;
        Ok(())
    }
}

fn map_password_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<PasswordRecord> {
    Ok(PasswordRecord {
        id: row.get(0)?,
        value: row.get(1)?,
        source: row.get(2)?,
        pinned: row.get::<_, i64>(3)? != 0,
        disabled: row.get::<_, i64>(4)? != 0,
        success_count: row.get(5)?,
        last_success_at: row.get(6)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SmartZipDb;

    #[test]
    fn batch_import_preserves_duplicates_pins_and_rolls_back_invalid_utf8() {
        let db = SmartZipDb::in_memory().unwrap();
        let repo = PasswordRepository::new(db.connection());
        let id = repo
            .upsert(NewPassword {
                value: "kept",
                source: "manual",
                pinned: true,
            })
            .unwrap();
        repo.record_success(id).unwrap();
        repo.disable_many(&[id]).unwrap();
        assert_eq!(
            repo.import_lines(&b" kept \r\n\nnew\nkept\n"[..], "import")
                .unwrap(),
            3
        );
        let kept = repo.get_by_id(id).unwrap().unwrap();
        assert!(repo.get_by_value(" kept ").unwrap().is_some());
        assert!(kept.pinned && !kept.disabled);
        assert_eq!(kept.success_count, 1);
        assert_eq!(kept.source, "import");
        assert!(repo
            .import_lines(&b"rolled-back\n\xff"[..], "import")
            .is_err());
        assert!(repo.get_by_value("rolled-back").unwrap().is_none());
        // A failure midway through a bulk update must not leave partial disables.
        db.connection().execute_batch("CREATE TRIGGER reject_disable BEFORE UPDATE ON passwords WHEN NEW.value = 'new' BEGIN SELECT RAISE(ABORT, 'test failure'); END;").unwrap();
        let new = repo.get_by_value("new").unwrap().unwrap();
        assert!(repo.disable_many(&[id, new.id]).is_err());
        assert!(!repo.get_by_id(id).unwrap().unwrap().disabled);
    }

    #[test]
    fn ranking_index_matches_order_without_temporary_sort() {
        let db = SmartZipDb::in_memory().unwrap();
        let repo = PasswordRepository::new(db.connection());
        repo.import_lines(&b"first\nsecond\nthird\nfourth"[..], "import")
            .unwrap();
        db.connection().execute_batch("UPDATE passwords SET last_success_at = '' WHERE id = 2; UPDATE passwords SET pinned = 1 WHERE id = 4;").unwrap();
        assert_eq!(
            repo.ranked_candidates(4)
                .unwrap()
                .iter()
                .map(|p| p.id)
                .collect::<Vec<_>>(),
            vec![4, 1, 2, 3]
        );
        let plan = db.connection().prepare("EXPLAIN QUERY PLAN SELECT * FROM passwords WHERE disabled = 0 ORDER BY pinned DESC, success_count DESC, COALESCE(last_success_at, '') DESC,  id ASC LIMIT 128").unwrap().query_map([], |row| row.get::<_, String>(3)).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap();
        assert!(
            plan.iter().any(|line| line.contains("idx_passwords_rank")),
            "{plan:?}"
        );
        assert!(
            !plan.iter().any(|line| line.contains("TEMP B-TREE")),
            "{plan:?}"
        );
    }

    #[test]
    fn upsert_and_rank_passwords() {
        let db = SmartZipDb::in_memory().unwrap();
        let repo = PasswordRepository::new(db.connection());

        let first = repo
            .upsert(NewPassword {
                value: "密码一",
                source: "manual",
                pinned: false,
            })
            .unwrap();
        let second = repo
            .upsert(NewPassword {
                value: "password-two",
                source: "clipboard",
                pinned: true,
            })
            .unwrap();
        repo.record_success(first).unwrap();
        repo.record_success(first).unwrap();

        let ranked = repo.ranked_candidates(10).unwrap();
        assert_eq!(ranked[0].id, second);
        assert_eq!(ranked[1].id, first);
        assert_eq!(ranked[1].value, "密码一");
    }
}
