//! CLI spelling only. The actual previews and corrections are SDK operations.
use smartzip_archive::zip_names::NameCatalog;
use smartzip_core::EncodingMode;
use smartzip_encoding::{NameRules, NameTransform};
use std::{
    fs::File,
    io::{self, Read, Write},
    path::PathBuf,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Debug, Default, clap::Args)]
#[group(id = "name_changes", multiple = true)]
pub(super) struct Changes {
    /// Decode a ZIP member by original index: INDEX=CODEC. Repeatable.
    #[arg(long)]
    decode_name: Vec<String>,
    /// Undo a wrong decoding losslessly: INDEX=FROM:TO. Repeatable.
    #[arg(long)]
    repair_name: Vec<String>,
    /// Load index-scoped corrections saved by enc.
    #[arg(long)]
    name_rules: Option<PathBuf>,
}

impl Changes {
    pub(super) fn empty(&self) -> bool {
        self.decode_name.is_empty() && self.repair_name.is_empty() && self.name_rules.is_none()
    }
    pub(super) fn rules(&self, default: Option<String>) -> Result<NameRules> {
        let mut rules: NameRules = if let Some(path) = &self.name_rules {
            let file = File::open(path)?;
            if file.metadata()?.len() > 16 * 1024 * 1024 {
                return Err("name rules file too large".into());
            }
            serde_json::from_reader(file.take(16 * 1024 * 1024 + 1))?
        } else {
            NameRules::default()
        };
        if default.is_some() {
            rules.default = default;
        }
        for value in &self.decode_name {
            let (i, codec) = value.split_once('=').ok_or("expected INDEX=CODEC")?;
            rules.overrides.insert(
                i.parse()?,
                NameTransform::Decode {
                    encoding: codec.into(),
                },
            );
        }
        for value in &self.repair_name {
            let (i, pair) = value.split_once('=').ok_or("expected INDEX=FROM:TO")?;
            let (from, to) = pair.split_once(':').ok_or("expected INDEX=FROM:TO")?;
            rules.overrides.insert(
                i.parse()?,
                NameTransform::Repair {
                    from: from.into(),
                    to: to.into(),
                },
            );
        }
        if !rules.valid_for(usize::MAX) {
            return Err("unknown encoding in name rules".into());
        }
        Ok(rules)
    }
    pub(super) fn mode(&self, requested: EncodingMode, roots: usize) -> Result<EncodingMode> {
        if self.empty() {
            return Ok(requested);
        }
        if roots != 1 {
            return Err("scoped name rules require exactly one archive".into());
        }
        let default = if let EncodingMode::Override(codec) = requested {
            Some(codec)
        } else {
            None
        };
        Ok(EncodingMode::PerMember(self.rules(default)?))
    }
}

#[derive(Debug, clap::Args)]
pub(super) struct Preview {
    #[command(flatten)]
    changes: Changes,
    /// Set the default codec for unmarked legacy names.
    #[arg(long)]
    encoding: Option<String>,
    /// Inspect these original indices instead of a representative sample.
    #[arg(long, value_delimiter = ',')]
    index: Vec<u32>,
    /// Include every entry in the detailed comparison.
    #[arg(long, conflicts_with = "index")]
    all: bool,
    /// Save only codec rules (no names, secrets or archive paths); never overwrite.
    #[arg(long)]
    save_name_rules: Option<PathBuf>,
    /// Read a known input password from one line of stdin.
    #[arg(long)]
    password_stdin: bool,
}
impl Preview {
    pub(super) fn password(&self) -> Result<Option<String>> {
        if !self.password_stdin {
            return Ok(None);
        }
        let mut value = String::new();
        if io::stdin().read_line(&mut value)? == 0 {
            return Err("expected one line on stdin".into());
        }
        Ok(Some(value.trim_end_matches(['\r', '\n']).to_owned()))
    }

    pub(super) fn render(
        &self,
        result: &smartzip_engine::ListArchiveResult,
        json: bool,
    ) -> Result<()> {
        if result.detected_format != Some(smartzip_core::ArchiveFormat::Zip) {
            if !self.changes.empty() || self.encoding.is_some() || self.save_name_rules.is_some() {
                return Err("name rules require ZIP metadata".into());
            }
            let names: Vec<_> = result
                .entries
                .iter()
                .map(|e| e.path.to_string_lossy())
                .collect();
            if json {
                println!(
                    "{}",
                    serde_json::json!([{"encoding":"auto","ok":true,"names":names,"error":null}])
                )
            } else {
                for (i, name) in
                    names
                        .iter()
                        .enumerate()
                        .take(if self.all { usize::MAX } else { 12 })
                {
                    println!("#{i} {name:?}");
                }
            }
            return Ok(());
        }
        let catalog = NameCatalog::open(&result.input)?;
        if result.entries.len() != catalog.len() {
            return Err("ZIP metadata and native index count differ".into());
        }
        let rules = self.changes.rules(
            self.encoding
                .clone()
                .filter(|s| !s.eq_ignore_ascii_case("auto")),
        )?;
        if !rules.valid_for(catalog.len()) {
            return Err("unknown ZIP member index".into());
        }
        let mut indices = if self.all {
            (0..catalog.len() as u32).collect()
        } else if self.index.is_empty() {
            catalog.representative(8)
        } else {
            self.index.clone()
        };
        if !self.all {
            for &i in rules.overrides.keys() {
                if !indices.contains(&i) {
                    indices.push(i)
                }
            }
        }
        let mut samples = Vec::new();
        for i in indices {
            let preview = catalog.preview(i, &rules)?;
            let raw = catalog.raw(i).unwrap();
            if json {
                let mut value = serde_json::to_value(preview)?;
                value["raw_hex"] =
                    serde_json::Value::String(raw.iter().map(|b| format!("{b:02x}")).collect());
                samples.push(value);
            } else {
                println!(
                    "#{i}  {}  {:.0}%  {:?}",
                    preview.encoding,
                    preview.confidence * 100.0,
                    preview.automatic
                );
                if preview.selected.as_ref() != Some(&preview.automatic) {
                    println!(
                        "  selected  {:?}",
                        preview.selected.as_deref().unwrap_or("<cannot decode>")
                    );
                }
                for candidate in preview.candidates {
                    if let NameTransform::Decode { encoding } = candidate.transform {
                        println!("  {encoding:14} {:?}", candidate.name)
                    }
                }
                for repair in preview.repairs {
                    if let NameTransform::Repair { from, to } = repair.transform {
                        println!("  --repair-name {i}={from}:{to}  {:?}", repair.name)
                    }
                }
            }
        }
        if let Some(path) = &self.save_name_rules {
            // Reject invalid rules before creating the file.
            for i in 0..catalog.len() {
                catalog.name(i as u32, &rules)?;
            }
            let mut file = File::create_new(path)?;
            serde_json::to_writer_pretty(&mut file, &rules)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
        }
        if json {
            // Keep the historical array schema, but do not hold all full
            // name variants simultaneously on a large directory.
            let mut output = io::BufWriter::new(io::stdout().lock());
            output.write_all(b"[")?;
            for label in
                std::iter::once("auto").chain(smartzip_encoding::CANDIDATES.iter().copied())
            {
                let rule = NameRules {
                    default: Some(label.to_owned()),
                    ..Default::default()
                };
                let active = if label == "auto" { &rules } else { &rule };
                let mut entry = match catalog.names(active) {
                    Ok(names) => {
                        serde_json::json!({"encoding":label,"ok":true,"names":names,"error":null})
                    }
                    Err(error) => {
                        serde_json::json!({"encoding":label,"ok":false,"names":[],"error":error.to_string()})
                    }
                };
                if label == "auto" {
                    entry["samples"] = serde_json::Value::Array(std::mem::take(&mut samples));
                    entry["rules"] = serde_json::to_value(&rules)?;
                }
                if label != "auto" {
                    output.write_all(b",")?;
                }
                serde_json::to_writer(&mut output, &entry)?;
            }
            output.write_all(b"]\n")?;
            output.flush()?;
        }
        Ok(())
    }
}
