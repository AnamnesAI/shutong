//! Shared pure-std `ST_HOME` isolation, path derivation, and credential resolution policy.
//!
//! No external crate dependencies and no access to real system credentials.

pub mod data_paths;
pub mod home_policy;
pub use data_paths::*;
pub use home_policy::*;
