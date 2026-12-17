//! Property-based tests for the input-validation and placement primitives.

use proptest::prelude::*;
use std::path::{Component, Path};
use tierstore::{fsutil, paths};

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    // Any accepted untrusted path is absolute, normalised and free of `..`/control characters.
    #[test]
    fn parse_untrusted_output_is_clean(s in "\\PC{0,64}|/[a-z./\\x00-\\x1f]{0,40}") {
        if let Ok(p) = paths::parse_untrusted(&s) {
            prop_assert!(p.is_absolute());
            prop_assert!(p.components().all(|c| matches!(c, Component::RootDir | Component::Normal(_))));
            prop_assert!(!p.to_string_lossy().chars().any(|c| c.is_control()));
        }
    }

    // Any `..` segment is rejected regardless of position.
    #[test]
    fn parse_untrusted_rejects_parent(pre in "[a-z]{1,8}(/[a-z]{1,8}){0,3}", post in "([a-z]{1,8}/){0,3}[a-z]{0,8}") {
        let s = format!("/{pre}/../{post}");
        prop_assert!(paths::parse_untrusted(&s).is_err());
    }

    // Keys accepted by valid_key never escape the remote folder.
    #[test]
    fn valid_key_never_escapes(k in "[a-zA-Z0-9/_.\\- ~%:]{0,40}") {
        if paths::valid_key(&k) {
            prop_assert!(!k.starts_with('/'));
            prop_assert!(!k.split('/').any(|seg| seg == ".." || seg.is_empty()));
        }
    }

    // Every key we generate from a hex content id is valid.
    #[test]
    fn generated_object_keys_are_valid(cid in "[0-9a-f]{64}") {
        prop_assert!(paths::valid_key(&tierstore::backend::object_key(&cid)));
    }

    // rename_noclobber never replaces an existing destination and never loses the source.
    #[test]
    fn rename_noclobber_never_clobbers(a in proptest::collection::vec(any::<u8>(), 0..256), b in proptest::collection::vec(any::<u8>(), 0..256), dest_exists in any::<bool>()) {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("src");
        let dst = d.path().join("dst");
        std::fs::write(&src, &a).unwrap();
        if dest_exists { std::fs::write(&dst, &b).unwrap(); }
        let r = fsutil::rename_noclobber(&src, &dst);
        if dest_exists {
            prop_assert!(r.is_err());
            prop_assert_eq!(std::fs::read(&src).unwrap(), a);
            prop_assert_eq!(std::fs::read(&dst).unwrap(), b);
        } else {
            prop_assert!(r.is_ok());
            prop_assert!(!Path::new(&src).exists());
            prop_assert_eq!(std::fs::read(&dst).unwrap(), a);
        }
    }
}
