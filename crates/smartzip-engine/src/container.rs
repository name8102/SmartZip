use smartzip_core::BusinessContainerKind;
use std::fs::File;
use std::path::Path;
use zip::ZipArchive;

/// Check if a ZIP listing indicates a business container.
///
/// Only inspects entry paths — does not extract or decompress.
pub fn classify_zip_listing(
    entry_paths: &[String],
    _has_archive_entries: bool,
) -> Option<BusinessContainerKind> {
    // Document manifests belong at the root. A backup containing parts
    // of unrelated documents in separate directories is not a document.
    let has = |name: &str| {
        entry_paths
            .iter()
            .any(|e| e.trim_start_matches("./") == name)
    };

    if has("[Content_Types].xml") {
        if has("word/document.xml") {
            return Some(BusinessContainerKind::OfficeDocx);
        }
        if has("xl/workbook.xml") {
            return Some(BusinessContainerKind::OfficeXlsx);
        }
        if has("ppt/presentation.xml") {
            return Some(BusinessContainerKind::OfficePptx);
        }
    }

    if has("mimetype") && has("content.xml") && has("META-INF/manifest.xml") {
        return Some(BusinessContainerKind::OpenDocument);
    }

    if has("AppxManifest.xml") && has("AppxBlockMap.xml") {
        return Some(BusinessContainerKind::WindowsPackage);
    }

    if has("mimetype") && has("META-INF/container.xml") {
        return Some(BusinessContainerKind::Epub);
    }

    if has("AndroidManifest.xml") && (has("classes.dex") || has("resources.arsc")) {
        return Some(BusinessContainerKind::Apk);
    }

    if has("META-INF/MANIFEST.MF") {
        let has_class = entry_paths.iter().any(|e| e.ends_with(".class"));
        if has_class {
            return Some(BusinessContainerKind::Jar);
        }
    }

    None
}

pub fn classify_zip_path(path: &Path) -> Option<BusinessContainerKind> {
    let file = File::open(path).ok()?;
    let mut archive = ZipArchive::new(file).ok()?;
    let mut entry_paths = Vec::new();
    for index in 0..archive.len() {
        let entry = archive.by_index(index).ok()?;
        entry_paths.push(entry.name().ok()?.into_owned());
    }
    classify_zip_listing(&entry_paths, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_manifests_are_required_and_jar_does_not_require_a_nested_zip() {
        let cases: &[(&[&str], Option<BusinessContainerKind>)] = &[
            (&["a/[Content_Types].xml", "b/word/document.xml"], None),
            (
                &["mimetype", "content.xml", "META-INF/manifest.xml"],
                Some(BusinessContainerKind::OpenDocument),
            ),
            (
                &["AppxManifest.xml", "AppxBlockMap.xml"],
                Some(BusinessContainerKind::WindowsPackage),
            ),
            (
                &["META-INF/MANIFEST.MF", "pkg/Test.class"],
                Some(BusinessContainerKind::Jar),
            ),
        ];
        for (names, expected) in cases {
            let entries: Vec<_> = names.iter().map(|n| n.to_string()).collect();
            assert_eq!(&classify_zip_listing(&entries, false), expected);
        }
    }

    #[test]
    fn detects_docx() {
        let entries = vec![
            "[Content_Types].xml".into(),
            "word/document.xml".into(),
            "word/styles.xml".into(),
        ];
        assert_eq!(
            classify_zip_listing(&entries, false),
            Some(BusinessContainerKind::OfficeDocx)
        );
    }

    #[test]
    fn detects_xlsx() {
        let entries = vec![
            "[Content_Types].xml".into(),
            "xl/workbook.xml".into(),
            "xl/sharedStrings.xml".into(),
        ];
        assert_eq!(
            classify_zip_listing(&entries, false),
            Some(BusinessContainerKind::OfficeXlsx)
        );
    }

    #[test]
    fn detects_epub() {
        let entries = vec![
            "mimetype".into(),
            "META-INF/container.xml".into(),
            "OEBPS/content.opf".into(),
        ];
        assert_eq!(
            classify_zip_listing(&entries, false),
            Some(BusinessContainerKind::Epub)
        );
    }

    #[test]
    fn detects_apk() {
        let entries = vec![
            "AndroidManifest.xml".into(),
            "classes.dex".into(),
            "resources.arsc".into(),
        ];
        assert_eq!(
            classify_zip_listing(&entries, false),
            Some(BusinessContainerKind::Apk)
        );
    }

    #[test]
    fn image_only_zip_is_not_a_business_container() {
        let entries = vec![
            "001.jpg".into(),
            "002.jpg".into(),
            "003.jpg".into(),
            "004.png".into(),
        ];
        assert_eq!(classify_zip_listing(&entries, false), None);
    }

    #[test]
    fn fake_docx_real_zip_not_detected() {
        let entries = vec!["file1.txt".into(), "file2.txt".into()];
        assert_eq!(classify_zip_listing(&entries, false), None);
    }

    #[test]
    fn plain_zip_not_detected() {
        let entries = vec!["data.bin".into(), "readme.txt".into()];
        assert_eq!(classify_zip_listing(&entries, false), None);
    }
}
