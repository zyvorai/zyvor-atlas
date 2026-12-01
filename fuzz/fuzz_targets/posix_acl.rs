// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! The `system.posix_acl_*` extended attribute, as a client sends it.
#![no_main]

use atlas_native::acl::Acl;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(acl) = Acl::parse(data) else {
        return;
    };
    // What is accepted is stored as it was sent.
    assert_eq!(acl.encode(), data);
    let mode = acl.apply_to_mode(0o644);
    let mut changed = acl.clone();
    changed.chmod(mode);
    // Both derived ACLs must still be ones the parser accepts.
    assert!(Acl::parse(&changed.encode()).is_ok());
    let (created, _) = acl.create_masq(0o600);
    assert!(Acl::parse(&created.encode()).is_ok());
});
