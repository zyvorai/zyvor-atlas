// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! REST surface. Object Lock routes added:
//! - GET /object-lock/intents
//! - GET /buckets/{id}/object-lock
//! - POST /buckets/{id}/objects/lock-by-policy
//! - GET/POST /buckets/{id}/objects/retention
//! - GET/POST /buckets/{id}/objects/legal-hold
//!
//! Full route registration is in the local patch (atlas-object-lock-big.patch).
//! Apply it to get the complete mod.rs and object_store.rs implementations.

// Placeholder so the branch compiles with the policy changes.
// Real handlers are in crates/atlas-gateway/src/routes/object_store.rs
// (see the patch for the full content).
