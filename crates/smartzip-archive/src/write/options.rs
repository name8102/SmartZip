use super::*;

pub fn format_for(path: &Path) -> Option<&'static str> {
    let file = path.file_name()?.to_str()?.to_ascii_lowercase();
    let base = file.strip_suffix(".001").unwrap_or(&file);
    match base.rsplit_once('.')?.1 {
        "tgz" => Some("tar.gz"),
        "tbz" | "tbz2" => Some("tar.bz2"),
        "txz" => Some("tar.xz"),
        "tzst" => Some("tar.zst"),
        "gzip" => Some("gz"),
        "bzip2" => Some("bz2"),
        "zstd" => Some("zst"),
        _ => FORMATS
            .iter()
            .copied()
            .filter(|f| base.ends_with(&format!(".{f}")))
            .max_by_key(|s| s.len()),
    }
}

pub(super) fn format(req: &WriteRequest) -> io::Result<&'static str> {
    if req.options.format.is_empty() {
        format_for(&req.output)
    } else {
        FORMATS
            .iter()
            .copied()
            .find(|f| f.eq_ignore_ascii_case(&req.options.format))
    }
    .ok_or_else(|| invalid("unknown archive format; specify a supported format"))
}

pub(super) fn handler(format: &str) -> &str {
    match format {
        "gz" => "gzip",
        "bz2" => "bzip2",
        "zst" => "zstd",
        other => other,
    }
}

pub(super) fn single(format: &str) -> bool {
    capabilities(format).is_some_and(|caps| caps.single)
}

pub(super) fn validate(req: &WriteRequest, format: &str) -> io::Result<()> {
    let opt = &req.options;
    if req.output.file_name().is_none() {
        return Err(invalid("output must name a file"));
    }
    validate_common(opt)?;
    validate_codec(
        opt,
        capabilities(format).ok_or_else(|| invalid("unknown archive format"))?,
    )?;
    if opt.files_only && (req.source.is_some() || !req.edits.is_empty()) {
        return Err(invalid("files_only accepts only explicit file inputs"));
    }
    if let Some(password) = opt.password.as_deref() {
        if opt.decrypt || password.is_empty() || password.contains('\0') {
            return Err(invalid("invalid output encryption settings"));
        }
        if !matches!(format, "7z" | "zip") {
            return Err(invalid("encryption requires ZIP or 7z"));
        }
    }
    if opt.comment.is_some() && format != "zip" {
        return Err(invalid("archive comment requires ZIP"));
    }
    if opt.comment.as_ref().is_some_and(|s| s.len() > 65535) {
        return Err(invalid("ZIP comment exceeds 65535 bytes"));
    }
    if opt.encrypt_headers == Some(true) && opt.password.is_none() && req.source.is_none() {
        return Err(invalid("header encryption requires a password"));
    }
    Ok(())
}

pub(super) fn validate_common(opt: &WriteOptions) -> io::Result<()> {
    if opt.volume_bytes == Some(0) {
        return Err(invalid("volume size must be positive"));
    }
    if opt.flatten && opt.contents_only {
        return Err(invalid("flatten and contents_only are mutually exclusive"));
    }
    if opt.include.len() + opt.exclude.len() > 1024 {
        return Err(invalid("too many path filters"));
    }
    if opt.threads.is_some_and(|v| v == 0 || v > 256) {
        return Err(invalid("threads must be 1..256"));
    }
    if opt.level.is_some_and(|v| v > 22) {
        return Err(invalid("invalid compression level"));
    }
    if opt
        .dictionary_bytes
        .is_some_and(|v| v == 0 || v > u32::MAX as u64)
    {
        return Err(invalid("invalid dictionary size"));
    }
    if opt.properties.len() > 64
        || opt.properties.iter().any(|(k, v)| {
            k.is_empty()
                || k.len() > 20
                || !k.bytes().all(|c| c.is_ascii_alphanumeric())
                || ["p", "password", "he", "em", "x", "mt", "s"]
                    .contains(&k.to_ascii_lowercase().as_str())
                || v.len() > 256
                || v.contains('\0')
        })
    {
        return Err(invalid("invalid, reserved or duplicate native property"));
    }
    Ok(())
}

pub(super) fn validate_codec(opt: &WriteOptions, caps: &Capabilities) -> io::Result<()> {
    let format = caps.format;
    if opt
        .level
        .is_some_and(|level| caps.levels.is_none_or(|max| level > max))
    {
        return Err(invalid(format!(
            "unsupported compression level for {format}"
        )));
    }
    if opt.threads.is_some() && !caps.threads {
        return Err(invalid(format!("unsupported thread setting for {format}")));
    }
    if opt.dictionary_bytes.is_some() && !caps.dictionary {
        return Err(invalid(format!("unsupported dictionary for {format}")));
    }
    if opt.solid.is_some() && !caps.solid || opt.encrypt_headers.is_some() && !caps.headers {
        return Err(invalid("solid mode and header encryption require 7z"));
    }
    if opt.method.as_ref().is_some_and(|v| {
        !caps
            .methods
            .iter()
            .any(|m| m.eq_ignore_ascii_case(v.split(':').next().unwrap_or("")))
    }) {
        return Err(invalid(format!(
            "unsupported compression method for {format}"
        )));
    }
    if format.ends_with("zst")
        && (opt.method.is_some() || opt.dictionary_bytes.is_some() || !opt.properties.is_empty())
    {
        return Err(invalid("Zstandard accepts level and threads only"));
    }
    Ok(())
}

pub(super) fn parameters(
    format: &str,
    opt: &WriteOptions,
) -> io::Result<smartzip_sevenzip::WriterOptions> {
    let mut props = BTreeMap::new();
    if let Some(n) = opt.level {
        props.insert("x".into(), n.to_string());
    }
    if let Some(n) = opt.threads {
        props.insert("mt".into(), n.to_string());
    }
    if let Some(method) = &opt.method {
        if method.is_empty() || method.contains('\0') {
            return Err(invalid("invalid compression method"));
        }
        let key = if format == "7z" || format == "xz" {
            "0"
        } else {
            "m"
        };
        props.insert(key.into(), method.clone());
    }
    if let Some(size) = opt.dictionary_bytes {
        let key = if format == "7z" || format == "xz" {
            "0d"
        } else {
            "d"
        };
        props.insert(key.into(), format!("{size}b"));
    }
    if let Some(solid) = opt.solid {
        props.insert("s".into(), if solid { "on" } else { "off" }.into());
    }
    if let Some(he) = opt.encrypt_headers {
        if he && opt.password.is_none() {
            return Err(invalid("header encryption requires a password"));
        }
        props.insert("he".into(), if he { "on" } else { "off" }.into());
    }
    if format == "zip" {
        props.insert("cu".into(), "on".into());
        if opt.password.is_some() {
            props.insert("em".into(), "AES256".into());
        }
    }
    for (k, v) in &opt.properties {
        if props.insert(k.to_ascii_lowercase(), v.clone()).is_some() {
            return Err(invalid("conflicting native properties"));
        }
    }
    Ok(smartzip_sevenzip::WriterOptions {
        format: handler(format).into(),
        password: opt.password.clone(),
        properties: props,
    })
}

/// A single combined archive uses an explicit output file. The other modes
/// require an output directory and derive filenames from selected roots.
pub fn plan_batch(
    inputs: Vec<PathBuf>,
    dest: &Path,
    grouping: Grouping,
    options: WriteOptions,
) -> io::Result<Vec<WriteRequest>> {
    plan_batch_named(inputs, dest, grouping, options, "{name}.{format}")
}
/// Templates change only the basename. They may not escape the destination.
pub fn plan_batch_named(
    inputs: Vec<PathBuf>,
    dest: &Path,
    grouping: Grouping,
    mut options: WriteOptions,
    template: &str,
) -> io::Result<Vec<WriteRequest>> {
    if inputs.is_empty() {
        return Err(invalid("select at least one input"));
    }
    if grouping == Grouping::Together {
        let req = WriteRequest {
            inputs,
            output: dest.into(),
            options,
            ..Default::default()
        };
        validate(&req, format(&req)?)?;
        return Ok(vec![req]);
    }
    if options.format.is_empty() {
        options.format = "7z".into()
    }
    options.format.make_ascii_lowercase();
    if !FORMATS.contains(&options.format.as_str()) {
        return Err(invalid("unknown batch format"));
    }
    if !dest.is_dir() {
        return Err(invalid("batch output must be an existing directory"));
    }
    let names = crate::paths::Names::new(dest);
    let mut groups = BTreeMap::<PathBuf, Vec<PathBuf>>::new();
    for path in inputs {
        let path = std::path::absolute(path)?;
        let key = if grouping == Grouping::Separate {
            path.clone()
        } else {
            path.parent()
                .ok_or_else(|| invalid("missing input directory"))?
                .to_owned()
        };
        groups.entry(key).or_default().push(path);
    }
    let mut outputs = std::collections::HashSet::new();
    let inputs_set: std::collections::HashSet<_> = groups
        .values()
        .flatten()
        .map(|path| path.canonicalize().map(|p| names.lock_key(&p)))
        .collect::<io::Result<_>>()?;
    let parent = dest.canonicalize()?;
    groups
        .into_iter()
        .enumerate()
        .map(|(i, (key, inputs))| {
            let name = key
                .file_name()
                .and_then(|v| v.to_str())
                .ok_or_else(|| invalid("missing valid input name"))?;
            let filename = template
                .replace("{index}", &(i + 1).to_string())
                .replace("{format}", &options.format)
                .replace("{name}", name);
            if matches!(filename.as_str(), "" | "." | "..")
                || filename.contains('\0')
                || !crate::safety::safe_component(&filename, true)
                || filename.contains(['/', '\\'])
            {
                return Err(invalid("unsafe output name"));
            }
            let output = dest.join(&filename);
            let actual = parent.join(&filename);
            if !outputs.insert(names.lock_key(Path::new(&filename))) {
                return Err(invalid(format!("two groups produce {}", output.display())));
            }
            if names
                .lock_key(&actual)
                .ancestors()
                .any(|p| inputs_set.contains(p))
            {
                return Err(invalid(
                    "a batch output would replace or be included in an input",
                ));
            }
            let req = WriteRequest {
                inputs,
                output,
                options: options.clone(),
                ..Default::default()
            };
            validate(&req, format(&req)?)?;
            Ok(req)
        })
        .collect()
}
