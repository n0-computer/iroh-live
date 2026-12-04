//! Compiles the Rust samples in `docs/` and in the crate READMEs as doctests.
//!
//! `build.rs` finds every Markdown page, so a new page needs no list entry.
//! A `rust` block compiles, a `rust,no_run` block compiles without running,
//! and a `rust,ignore` block is a fragment that is skipped. Run the samples
//! with `cargo test --doc -p iroh-live-doc-tests`.

#![cfg(doctest)]
#![allow(
    non_camel_case_types,
    reason = "the item names come from the file paths"
)]

include!(concat!(env!("OUT_DIR"), "/pages.rs"));
