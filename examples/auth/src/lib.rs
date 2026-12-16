//! Run the public examples with the demo's auth + SQLite feature set.
//! Keeping this in an unpublished package leaves the facade self-contained.
#![cfg(doctest)]
#![doc = include_str!("../../../docs/reference/auth.md")]
#![doc = include_str!("../../../docs/reference/sessions.md")]
#![doc = include_str!("../../../docs/reference/crypto.md")]
