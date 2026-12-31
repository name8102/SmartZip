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
        let Self::Members { catalog, indices } = self else {
            return Ok(());
        };
        root.verify_selection(
            catalog.id(),
            CatalogSelection::Members {
                entries: catalog.entries(),
                indices,
            },
        )?;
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
        let requested = payload.map(|p| p.id.as_str());
        request.payload = requested.map(str::to_owned);
        request.rules.root_scan = scan(self.detection);
        request.rules.max_scan_read_bytes = self.scan_remaining;
        request.rules.require_name_decision = self.require_name_decision;
        request.rules.encoding = self.encoding.clone();
        self.credential(&mut request, secret)?;
        let (success, report) = self.call(request).await?;
        check(&report, success, Phase::ReadingCatalog)?;
        let id = report.validate_catalog(requested)?.to_owned();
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
