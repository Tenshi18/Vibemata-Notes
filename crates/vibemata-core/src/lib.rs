//! Platform-independent core of Vibemata Notes.
//!
//! Shared by the GTK desktop app and (through generated bindings) the Android app,
//! so both clients interpret a vault identically. Must not depend on any UI toolkit.

pub mod crypto;
pub mod index;
pub mod markdown;
pub mod meta;
pub mod state;
pub mod vault;
pub mod watch;

#[cfg(test)]
mod test_util;
