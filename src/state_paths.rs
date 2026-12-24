//! State-path pieces shared by [`crate::state::StateLayout`] and the separate
//! `cola-companion` launcher crate (which cannot import the main crate).

use std::path::{Path, PathBuf};

/// `~/.cola`, the home-owned state directory.
pub(crate) fn home_state_dir(home: &Path) -> PathBuf {
    home.join(".cola")
}
