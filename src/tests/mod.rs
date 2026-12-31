//! The library's tests. They live inside the crate rather than under
//! `tests/` because most of them exercise its internal modules directly.

mod canonical_and_layers;
mod errors;
pub(crate) mod helpers;
mod image;
mod integration;
mod limits;
mod per_layer;
mod regression;
mod squashfs;
mod streaming;
mod suppressed_memory;
