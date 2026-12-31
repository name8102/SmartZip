use std::io::{Cursor, Write};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

pub fn zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for &(name, content) in entries {
        writer
            .start_file(
                name,
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
            )
            .unwrap();
        writer.write_all(content).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

pub fn extraction(
    inputs: Vec<std::path::PathBuf>,
    output: &std::path::Path,
    recursion_limit: Option<usize>,
) -> smartzip_engine::ExtractWorkflowRequest {
    smartzip_engine::ExtractWorkflowRequest {
        inputs,
        output_dir: output.into(),
        recursion_limit,
        encoding_mode: smartzip_core::EncodingMode::Auto,
        scanner: Default::default(),
        password_candidates: Default::default(),
        layout_policy: Default::default(),
        single_root_name_policy: Default::default(),
        embedded_scan_mode: Default::default(),
        force: false,
        limits: Default::default(),
    }
}
