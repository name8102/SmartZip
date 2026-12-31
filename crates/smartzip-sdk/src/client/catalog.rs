//! A selection is scoped to an ordered input, one payload and one directory
//! version. Only the service reopens these; the caller cannot supply ranges.
use super::*;
use crate::{CatalogEntry, Payload};

pub struct Discovery {
    pub coverage: Option<crate::ScanCoverage>,
    pub evidence: Evidence,
    pub payloads: Vec<Payload>,
}

#[derive(Debug)]
pub struct Catalog {
    inputs: Vec<PathBuf>,
    payload: Option<String>,
    selected: Option<Payload>,
    pub(super) encoding: Option<String>,
    id: String,
    entries: Vec<CatalogEntry>,
}

impl Catalog {
    pub fn entries(&self) -> &[CatalogEntry] {
        &self.entries
    }
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn payload(&self) -> Option<&str> {
        self.payload.as_deref()
    }
}

#[derive(Default, Debug, Clone, Copy)]
pub enum Target<'a> {
    #[default]
    Whole,
    Payload(&'a Payload),
    Members {
        catalog: &'a Catalog,
        indices: &'a [u32],
    },
}

impl Target<'_> {
    pub(super) fn bind(self, request: &mut Request) -> Result<()> {
        match self {
            Self::Whole => (),
            Self::Payload(payload) => request.payload = Some(payload.id.clone()),
            Self::Members { catalog, indices } => {
                ensure!(catalog.inputs == request.inputs, "选区与目录来源不一致");
                let mut unique: HashSet<_> = indices.iter().copied().collect();
                ensure!(
                    !indices.is_empty() && unique.len() == indices.len(),
                    "请选择不重复的目录成员"
                );
                for entry in &catalog.entries {
                    unique.remove(&entry.native.reference.index);
                }
                ensure!(unique.is_empty(), "所选成员不在目录中");
                request.catalog_id = Some(catalog.id.clone());
                request.payload = catalog.payload.clone();
                request.members = Some(indices.to_vec());
            }
        }
        Ok(())
    }

    /// Validate the root selection before accepting any derived files. The
    /// original index belongs only to this catalog, never to a descendant.
    pub(super) fn verify(self, report: &Report) -> Result<()> {
        let payload = match self {
            Self::Whole => return Ok(()),
            Self::Payload(p) => Some(p),
            Self::Members { catalog, .. } => catalog.selected.as_ref(),
        };
        let mut roots = report
            .archive_results
            .iter()
            .filter(|a| a.candidate.depth == 0);
        let root = roots.next().context("缺少所选归档")?;
        ensure!(roots.next().is_none(), "成员选区不能扩展到其他归档");
        if let Some(p) = payload {
            let c = &root.candidate;
            ensure!(
                root.payload.as_deref() == Some(p.id.as_str())
                    && c.source.as_deref() == Some("EmbeddedFinding")
                    && c.embedded_offset == Some(p.offset)
                    && c.embedded_size == p.size
                    && c.detected_format.as_ref() == Some(&p.format),
                "交付的内嵌归档与选区不一致"
            );
        }
        let Self::Members { catalog, indices } = self else {
            return Ok(());
        };
        ensure!(
            root.catalog_id.as_deref() == Some(catalog.id())
                && root.payload.as_deref() == catalog.payload(),
            "交付的目录版本与选区不一致"
        );
        let selected: HashSet<_> = indices.iter().copied().collect();
        let mut expected = HashSet::new();
        let mut allowed_dirs = HashSet::new();
        let directories: HashSet<_> = catalog
            .entries
            .iter()
            .filter(|entry| entry.is_dir && selected.contains(&entry.native.reference.index))
            .map(|entry| entry.path.as_path())
            .collect();
        for entry in &catalog.entries {
            let index = entry.native.reference.index;
            if selected.contains(&index)
                || entry
                    .path
                    .parent()
                    .is_some_and(|parent| parent.ancestors().any(|a| directories.contains(a)))
            {
                if entry.is_dir {
                    allowed_dirs.insert(index);
                } else {
                    expected.insert(index);
                }
            }
        }
        // A collapsed directory can be absent, but it cannot authorize a
        // same-named file. Published files must match the exact index set.
        for item in root.manifest.iter().flatten() {
            let allowed = match item.status.as_str() {
                "written" => &mut expected,
                "directory" => &mut allowed_dirs,
                _ => continue,
            };
            ensure!(
                item.index.is_some_and(|i| allowed.remove(&i)),
                "解压结果超出所选成员"
            );
        }
        ensure!(expected.is_empty(), "解压结果遗漏所选成员");
        Ok(())
    }
}

impl Client {
    pub async fn catalog(
        &self,
        group: &Group,
        payload: Option<&Payload>,
        secret: Option<&str>,
    ) -> Result<Catalog> {
        self.phase(Phase::ReadingCatalog);
        let mut request = group.request(Operation::List)?;
        request.payload = payload.map(|p| p.id.clone());
        request.rules.root_scan = scan(self.detection);
        request.rules.max_scan_read_bytes = self.scan_remaining;
        request.rules.require_name_decision = self.require_name_decision;
        request.rules.encoding = self.encoding.clone();
        self.credential(&mut request, secret)?;
        let (success, report) = self.call(request).await?;
        check(&report, success, Phase::ReadingCatalog)?;
        if let Some(payload) = payload {
            ensure!(
                report.payload.as_deref() == Some(payload.id.as_str()),
                "服务返回了不同的内嵌归档"
            );
        }
        let id = report
            .catalog_id
            .filter(|id| !id.is_empty())
            .context("缺少目录版本")?;
        let mut indices = HashSet::new();
        for entry in &report.entries {
            let reference = &entry.native.reference;
            ensure!(
                reference.catalog_id == id && indices.insert(reference.index),
                "归档目录不一致"
            );
        }
        Ok(Catalog {
            inputs: group.inputs.clone(),
            payload: report.payload,
            selected: payload.cloned(),
            encoding: self.encoding.clone(),
            id,
            entries: report.entries,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn receiving_a_directory_neither_requires_nor_accepts_a_same_named_file() {
        let entries = ["docs", "docs", "docs/page", "docs2/page"]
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
        let catalog = Catalog {
            inputs: vec!["/archive".into()],
            payload: None,
            selected: None,
            encoding: None,
            id: "v".into(),
            entries,
        };
        let target = Target::Members {
            catalog: &catalog,
            indices: &[1],
        };
        // Test both missing and extra members, independently of the planner.
        for mask in 0u32..16 {
            let manifest = (0..4)
                .filter(|i| mask & (1 << i) != 0)
                .map(|i| {
                    json!({
                        "index":i, "original":catalog.entries[i].path, "present":true,
                        "deliver":i != 1, "status": if i == 1 {"directory"} else {"written"}
                    })
                })
                .collect::<Vec<_>>();
            let report = serde_json::from_value(json!({
                "status":"completed","archive_results":[{
                    "catalog_id":"v","candidate":{"path":"/archive","depth":0},
                    "status":"extracted","written":(mask & !2).count_ones(),"manifest":manifest
                }]
            }))
            .unwrap();
            assert_eq!(
                target.verify(&report).is_ok(),
                matches!(mask, 4 | 6),
                "mask {mask}"
            );
        }
    }
}
