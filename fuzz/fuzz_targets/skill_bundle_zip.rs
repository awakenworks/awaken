#![no_main]

use std::collections::BTreeSet;

use awaken_ext_skills::parse_skill_md;
use awaken_resource_application::{
    MAX_SKILL_BUNDLE_BYTES, MAX_SKILL_FILE_BYTES, MAX_SKILL_FILES, UploadedSkillBundleFile,
    canonicalize_skill_bundle, normalize_bundle_path,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // 1. Untrusted Skill ZIP archive ingestion (zip bombs, path traversal, symlinks, UTF-8 SKILL.md).
    if let Ok(bundle) = canonicalize_skill_bundle(vec![UploadedSkillBundleFile {
        path: "upload.zip".into(),
        content: data.to_vec(),
        executable: false,
    }]) {
        assert!(bundle.files.len() <= MAX_SKILL_FILES);
        let mut total = 0usize;
        let mut folded = BTreeSet::new();
        let mut saw_skill_md = false;
        for file in &bundle.files {
            assert!(file.content.len() <= MAX_SKILL_FILE_BYTES);
            total = total.saturating_add(file.content.len());
            assert_eq!(
                normalize_bundle_path(&file.path).as_deref(),
                Ok(file.path.as_str()),
                "canonical bundle path must remain normalized"
            );
            assert!(
                folded.insert(file.path.to_lowercase()),
                "canonical bundle paths must be case-insensitively unique"
            );
            if file.path == "SKILL.md" {
                saw_skill_md = true;
                let text = std::str::from_utf8(&file.content)
                    .expect("canonical SKILL.md must be valid UTF-8");
                let spec = parse_skill_md("fuzz", text);
                assert!(spec.name.chars().count() <= 64);
                assert!(spec.description.chars().count() <= 1024);
            }
        }
        assert!(total <= MAX_SKILL_BUNDLE_BYTES);
        assert!(saw_skill_md, "canonical bundle must contain SKILL.md");
    }

    // 2. Direct untrusted `SKILL.md` frontmatter and path normalization parsing.
    if let Ok(text) = std::str::from_utf8(data) {
        let spec = parse_skill_md("fuzz", text);
        assert!(spec.name.chars().count() <= 64);
        assert!(spec.description.chars().count() <= 1024);
        if let Ok(normalized) = normalize_bundle_path(text) {
            assert!(!normalized.starts_with('/'));
            assert!(!normalized.contains('\\'));
            assert!(
                !normalized
                    .split('/')
                    .any(|part| part.is_empty() || matches!(part, "." | ".."))
            );
        }
    }
});
