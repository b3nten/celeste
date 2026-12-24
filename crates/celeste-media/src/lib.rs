//! Shared preparation of media that models and people exchange.
//!
//! The rules for what an image may look like when it is attached to a
//! message — which formats are understood, how large the bytes and pixels may
//! be, and how an oversized image is shrunk or re-encoded — belong in one
//! place so a file read by a tool and a screenshot pasted into chat look the
//! same on the wire.

pub mod image;
