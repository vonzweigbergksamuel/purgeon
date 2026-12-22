//! Listing one directory: names, types and, when wanted, sizes and times.
//!
//! `list_fd` calls `f(name, is_dir, allocated_bytes, mtime)` for every entry.
//! Symlinks are never reported as directories, so they are never followed.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(target_os = "macos"))]
mod portable;

#[cfg(target_os = "macos")]
pub use macos::{list_fd, Buf};
#[cfg(not(target_os = "macos"))]
pub use portable::{list_fd, Buf};

/// What to look up besides names. What was not asked for may be 0.
#[derive(Clone, Copy, PartialEq)]
pub enum Want {
    Names,
    Sizes,
    Times,
}
