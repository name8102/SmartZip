//! A selection is scoped to an ordered input, one payload and one directory
//! version. Only the service reopens these; the caller cannot supply ranges.
use super::*;
use crate::{CatalogEntry, CatalogSelection, Payload};

pub struct Discovery {
    pub coverage: Option<crate::ScanCoverage>,
    pub evidence: Evidence,
    pub payloads: Vec<Payload>,
}

#[derive(Debug)]
pub struct Catalog {
    inputs: Vec<PathBuf>,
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
        self.selected.as_ref().map(|p| p.id.as_str())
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

pub(super) struct BoundTarget<'a> {
    payload: Option<&'a Payload>,
    members: Option<(&'a str, CatalogSelection<'a>)>,
}

impl<'a> Target<'a> {
    pub(super) fn bind(self, request: &mut Request) -> Result<BoundTarget<'a>> {
        let (payload, members) = match self {
            Self::Whole => (None, None),
            Self::Payload(payload) => (Some(payload), None),
            Self::Members { catalog, indices } => {
                ensure!(catalog.inputs == request.inputs, "选区与目录来源不一致");
                let mut missing: HashSet<_> = indices.iter().copied().collect();
                ensure!(
                    !indices.is_empty() && missing.len() == indices.len(),
                    "请选择不重复的目录成员"
                );
                // Catalog construction validated provenance and uniqueness.
                // Probe likely dense slots first, but only native indices count:
                // a provider may reorder entries or omit indices.
                let mut has_directory = false;
                let likely = indices
                    .iter()
                    .filter_map(|&i| catalog.entries.get(i as usize));
                for entry in likely.chain(&catalog.entries) {
                    if missing.remove(&entry.native.reference.index) {
                        has_directory |= entry.is_dir;
                        if missing.is_empty() {
                            break;
                        }
                    }
                }
                ensure!(missing.is_empty(), "所选成员不在目录中");
                let selection = if has_directory {
                    CatalogSelection::Members {
                        entries: catalog.entries(),
                        indices,
                    }
                } else {
                    CatalogSelection::Files(indices)
                };
                request.catalog_id = Some(catalog.id.clone());
                request.members = Some(indices.to_vec());
                (catalog.selected.as_ref(), Some((catalog.id(), selection)))
            }
        };
        request.payload = payload.map(|p| p.id.clone());
        Ok(BoundTarget { payload, members })
    }
}

impl BoundTarget<'_> {
    /// Validate the root selection before accepting any derived files. The
    /// original index belongs only to this catalog, never to a descendant.
    pub(super) fn verify(self, report: &Report) -> Result<()> {
        let Self { payload, members } = self;
        if payload.is_none() && members.is_none() {
            return Ok(());
        }
        let root = report.selected_root(payload.map(|p| p.id.as_str()))?;
        if let Some(p) = payload {
            let c = &root.candidate;
            ensure!(
                c.source.as_deref() == Some("EmbeddedFinding")
                    && c.embedded_offset == Some(p.offset)
                    && c.embedded_size == p.size
                    && c.detected_format.as_ref() == Some(&p.format),
                "交付的内嵌归档与选区不一致"
            );
        }
        if let Some((id, selection)) = members {
            root.verify_selection(id, selection)?;
        }
        Ok(())
    }
}

/// An unresolved payload choice is never a successful catalog.
pub enum Listing {
    Choices(Vec<Payload>),
    Ready {
        id: String,
        entries: Vec<CatalogEntry>,
        format: Option<serde_json::Value>,
        encoding: Option<String>,
        encrypted: Option<bool>,
    },
}

impl Client {
    pub async fn list(&self, request: Request) -> Result<Listing> {
        ensure!(request.op == Operation::List, "需要目录请求");
        let (status, report) = self.call(&request).await?;
        if status.code() == Some(1) && report.category.as_deref() == Some("ambiguous_payload") {
            Payload::validate_choices(&report.payloads, request.payload.is_some())?;
            return Ok(Listing::Choices(report.payloads));
        }
        check(&report, status.success(), Phase::ReadingCatalog)?;
        let id = report
            .validate_catalog(request.payload.as_deref())?
            .to_owned();
        Ok(Listing::Ready {
            id,
            entries: report.entries,
            format: report.detected_format,
            encoding: report.encoding,
            encrypted: report.encrypted,
        })
    }

    pub async fn catalog(
        &self,
        group: &Group,
        payload: Option<&Payload>,
        secret: Option<&str>,
    ) -> Result<Catalog> {
        self.phase(Phase::ReadingCatalog);
        let mut request = group.request(Operation::List)?;
        let requested = payload.map(|p| p.id.as_str());
        request.payload = requested.map(str::to_owned);
        request.rules.root_scan = scan(self.detection);
        request.rules.max_scan_read_bytes = self.scan_remaining;
        request.rules.require_name_decision = self.require_name_decision;
        request.rules.encoding = self.encoding.clone();
        self.credential(&mut request, secret)?;
        let Listing::Ready { id, entries, .. } = self.list(request).await? else {
            return Err(failure("ambiguous_payload"));
        };
        Ok(Catalog {
            inputs: group.inputs.clone(),
            selected: payload.cloned(),
            encoding: self.encoding.clone(),
            id,
            entries,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_uses_native_indices_not_positions_or_names() {
        let catalog = Catalog {
            inputs: vec!["archive".into()],
            selected: None,
            encoding: None,
            id: "v".into(),
            entries: [(1, true), (0, false), (9, false)]
                .map(|(index, is_dir)| {
                    serde_json::from_value(serde_json::json!({
                        "path":"same", "is_dir":is_dir,
                        "native":{"reference":{"catalog_id":"v","index":index},
                            "kind":if is_dir {"Directory"} else {"File"}}
                    }))
                    .unwrap()
                })
                .into(),
        };
        for (indices, directory) in [
            (&[0][..], Some(false)),
            (&[9, 0], Some(false)),
            (&[1, 9], Some(true)),
            (&[2], None),
            (&[0, 0], None),
            (&[], None),
        ] {
            let mut request = Request::selected(Operation::Extract, catalog.inputs.clone());
            let bound = Target::Members {
                catalog: &catalog,
                indices,
            }
            .bind(&mut request);
            assert_eq!(
                bound
                    .ok()
                    .map(|b| matches!(b.members, Some((_, CatalogSelection::Members { .. })))),
                directory
            );
        }
    }
}
