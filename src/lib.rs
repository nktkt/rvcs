//! Content-addressed objects, repository storage, and operations for rvcs.

pub mod commands;
pub mod diff;
pub mod error;
pub mod index;
pub mod object;
pub mod refs;
pub mod repo;

pub use error::{Error, Result};
