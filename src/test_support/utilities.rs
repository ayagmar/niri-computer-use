//! Host utilities found on the test's own `PATH`, shared by unit, protocol and install
//! tests.

use std::path::PathBuf;

/// The utility's path on the test's own `PATH`.
pub(crate) fn locate(utility: &str) -> PathBuf {
    let path = std::env::var_os("PATH").unwrap();
    std::env::split_paths(&path)
        .map(|dir| dir.join(utility))
        .find(|file| file.is_file())
        .unwrap_or_else(|| panic!("{utility} not found on PATH"))
}
