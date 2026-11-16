#![no_main]
//! Path guard: canonicalisation yields an absolute `..`-free fixed point, and
//! the deny decision is stable across it, so traversal can't flip the verdict.

use libfuzzer_sys::fuzz_target;
use saturn::fuzz_api::safe_canonicalize;
use saturn::tools::protected::ProtectedPaths;
use std::path::{Component, Path};

fuzz_target!(|raw: &str| {
    if raw.contains('\0') {
        return;
    }
    let guard = ProtectedPaths::from_config(&["/etc/shadow".into(), "/root".into()]);
    let path = Path::new(raw);
    let protected = guard.is_protected(path);
    let Some(canonical) = safe_canonicalize(path) else {
        assert!(protected, "unresolvable path must be denied: {raw:?}");
        return;
    };
    assert!(canonical.is_absolute(), "{raw:?} -> {canonical:?}");
    assert!(
        !canonical
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir)),
        "{raw:?} -> {canonical:?}"
    );
    // Pseudo-filesystems change between calls; all are denied unconditionally.
    if ["/proc", "/sys", "/dev"]
        .iter()
        .any(|root| canonical.starts_with(root))
    {
        assert!(protected, "{raw:?}");
        return;
    }
    assert_eq!(
        safe_canonicalize(&canonical).as_ref(),
        Some(&canonical),
        "{raw:?}"
    );
    assert_eq!(
        guard.is_protected(&canonical),
        protected,
        "{raw:?} -> {canonical:?}"
    );
});
