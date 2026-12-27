//! Shared helpers for integration tests.
//!
//! Every test binary compiles this whole tree but uses only the part it needs,
//! so unused helpers are allowed rather than reported as dead code.

#[allow(dead_code)]
pub mod blocked_model;
#[allow(dead_code)]
pub mod persistence;
#[allow(dead_code)]
pub mod postgres_fixture;
#[allow(dead_code)]
pub mod recording_verifier;
#[allow(dead_code)]
pub mod redis_fixture;
#[allow(dead_code)]
pub mod redis_proxy;
#[allow(dead_code)]
pub mod services;
#[allow(dead_code)]
pub mod sqlite_fixture;
#[allow(dead_code)]
pub mod sse;
