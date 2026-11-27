//! File and IO primitives (docs/architecture.md §7).

pub mod byte_source;
pub mod dataset_builder;
pub mod file;
pub mod file_ref;
mod pixel_replacement;
pub mod reader;
pub mod temp;
pub mod trace;
pub mod writer;

pub use file_ref::{DirectoryRef, PathFile, TempFileProvider};
pub use temp::create_unique_file;
