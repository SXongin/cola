//! Real fixture directories: the suite's one fixture root, paths minted here.

use std::path::PathBuf;
use std::sync::OnceLock;

/// The suite-wide fixture root. It lives for the whole test binary — a
/// fixture only stats these paths, never writes into them — so sharing them
/// across tests is safe, and one root costs one temp directory.
fn root() -> &'static tempfile::TempDir {
    static ROOT: OnceLock<tempfile::TempDir> = OnceLock::new();
    ROOT.get_or_init(|| tempfile::tempdir().expect("the fixture root"))
}

/// The absolute path of `name` below the fixture root, created now.
///
/// Every fixture that hands a Session or a Pending a directory mints it here:
/// since #1341 the prompt path's gone-directory check (#450) runs for real in
/// tests too, so a fixture seeded at an abstract path (`/work`) that no disk
/// carries would refuse its own prompt.
pub(crate) fn fixture_dir(name: &str) -> String {
    let dir: PathBuf = root().path().join(name);
    std::fs::create_dir_all(&dir).expect("a fixture directory");
    dir.to_string_lossy().into_owned()
}
