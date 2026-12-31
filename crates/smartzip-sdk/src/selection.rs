//! Check successful service reports before accepting any staged output.
//! Session extraction has its own partial-success contract.
use crate::{Archive, CatalogEntry, Report};
use std::{collections::HashSet, io};

/// The authorization captured at selection time, not derived from the output.
pub enum CatalogSelection<'a> {
    /// The entire bound catalog, not every payload in its carrier.
    Whole,
    /// A file-only picker never authorizes directory expansion.
    Files(&'a [u32]),
    /// A picker that exposes directories must retain the original catalog.
    Members {
        entries: &'a [CatalogEntry],
        indices: &'a [u32],
    },
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

impl Report {
    /// Verify catalog provenance and uniqueness before presenting any member.
    pub fn validate_catalog(&self, payload: Option<&str>) -> io::Result<&str> {
        if self.payload.as_deref() != payload {
            return Err(invalid("服务返回了不同的内嵌归档"));
        }
        let id = self
            .catalog_id
            .as_deref()
            .filter(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| invalid("缺少有效的目录版本"))?;
        let mut seen = HashSet::new();
        for entry in &self.entries {
            let reference = &entry.native.reference;
            if reference.catalog_id != id || !seen.insert(reference.index) {
                return Err(invalid("归档目录不一致"));
            }
        }
        Ok(id)
    }

    /// Only root indices belong to the selected catalog; descendants may
    /// reuse them, but another root is never implied by a selection.
    pub fn selected_root(&self, payload: Option<&str>) -> io::Result<&Archive> {
        let mut roots = self
            .archive_results
            .iter()
            .filter(|a| a.candidate.depth == 0);
        let root = roots.next().ok_or_else(|| invalid("缺少所选归档"))?;
        if roots.next().is_some() || root.payload.as_deref() != payload {
            return Err(invalid("交付的归档与选区不一致"));
        }
        Ok(root)
    }
}

impl Archive {
    /// Verify exact file membership. A collapsed directory can be absent,
    /// but it cannot authorize a same-named file.
    pub fn verify_selection(
        &self,
        catalog_id: &str,
        selection: CatalogSelection<'_>,
    ) -> io::Result<()> {
        if self.catalog_id.as_deref() != Some(catalog_id) {
            return Err(invalid("交付的目录版本与选区不一致"));
        }
        let indices = match selection {
            CatalogSelection::Whole => return Ok(()),
            CatalogSelection::Files(ids) | CatalogSelection::Members { indices: ids, .. } => ids,
        };
        let selected: HashSet<_> = indices.iter().copied().collect();
        if selected.is_empty() || selected.len() != indices.len() {
            return Err(invalid("请选择不重复的目录成员"));
        }
        let mut allowed_dirs = HashSet::new();
        let mut expected = if let CatalogSelection::Members { entries, .. } = selection {
            let mut files = HashSet::new();
            let directories: HashSet<_> = entries
                .iter()
                .filter(|entry| entry.is_dir && selected.contains(&entry.native.reference.index))
                .map(|entry| entry.path.as_path())
                .collect();
            for entry in entries {
                let reference = &entry.native.reference;
                if reference.catalog_id != catalog_id {
                    return Err(invalid("归档目录不一致"));
                }
                let index = reference.index;
                if selected.contains(&index)
                    || entry
                        .path
                        .parent()
                        .is_some_and(|parent| parent.ancestors().any(|a| directories.contains(a)))
                {
                    if entry.is_dir {
                        allowed_dirs.insert(index);
                    } else {
                        files.insert(index);
                    }
                }
            }
            if !selected
                .iter()
                .all(|i| files.contains(i) || allowed_dirs.contains(i))
            {
                return Err(invalid("所选成员不在目录中"));
            }
            files
        } else {
            selected
        };
        for item in self.manifest.iter().flatten() {
            let allowed = match item.status.as_str() {
                "written" => &mut expected,
                "directory" => &mut allowed_dirs,
                _ => continue,
            };
            if !item.index.is_some_and(|i| allowed.remove(&i)) {
                return Err(invalid("解压结果超出所选成员"));
            }
        }
        if !expected.is_empty() {
            return Err(invalid("解压结果遗漏所选成员"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn catalog_rejects_foreign_references_and_duplicate_indices() {
        let id = "a".repeat(64);
        let entry = |i| {
            json!({"path":"x","is_dir":false,"native":{
                "kind":"File","reference":{"catalog_id":id,"index":i}
            }})
        };
        let mut report: Report = serde_json::from_value(json!({
            "status":"completed", "payload":"root", "catalog_id":id,
            "entries":[entry(0),entry(1)]
        }))
        .unwrap();
        assert_eq!(report.validate_catalog(Some("root")).unwrap(), id);
        assert!(report.validate_catalog(None).is_err());
        report.entries[1].native.reference.catalog_id = "b".repeat(64);
        assert!(report.validate_catalog(Some("root")).is_err());
        report.entries[1].native.reference.catalog_id = id;
        report.entries[1].native.reference.index = 0;
        assert!(report.validate_catalog(Some("root")).is_err());
    }

    #[test]
    fn receiving_a_directory_neither_requires_nor_accepts_a_same_named_file() {
        let entries: Vec<CatalogEntry> = ["docs", "docs", "docs/page", "docs2/page"]
            .into_iter()
            .enumerate()
            .map(|(index, path)| {
                serde_json::from_value(json!({
                    "path": path, "is_dir": index == 1,
                    "native": {"reference":{"catalog_id":"v","index":index},
                        "kind":if index == 1 { "Directory" } else { "File" }}
                }))
                .unwrap()
            })
            .collect();
        // Test both missing and extra members, independently of the planner.
        for mask in 0u32..16 {
            let manifest = (0..4)
                .filter(|i| mask & (1 << i) != 0)
                .map(|i| {
                    json!({
                        "index":i, "original":entries[i].path, "present":true,
                        "deliver":i != 1, "status": if i == 1 {"directory"} else {"written"}
                    })
                })
                .collect::<Vec<_>>();
            let report: Report = serde_json::from_value(json!({
                "status":"completed","archive_results":[{
                    "catalog_id":"v","candidate":{"path":"/archive","depth":0},
                    "status":"extracted","written":(mask & !2).count_ones(),"manifest":manifest
                }]
            }))
            .unwrap();
            let root = report.selected_root(None).unwrap();
            assert!(report.selected_root(Some("other")).is_err());
            assert!(root
                .verify_selection("other", CatalogSelection::Whole)
                .is_err());
            assert_eq!(
                root.verify_selection("v", CatalogSelection::Files(&[2]))
                    .is_ok(),
                mask == 4
            );
            assert_eq!(
                root.verify_selection(
                    "v",
                    CatalogSelection::Members {
                        entries: &entries,
                        indices: &[1]
                    }
                )
                .is_ok(),
                matches!(mask, 4 | 6),
                "mask {mask}"
            );
        }
    }
}
