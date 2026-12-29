//! Reads the commit a build is made from. Used by the build script (and compiled into the tests).

use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Checkout {
    pub commit: String,
    /// Files that change when another commit is checked out or made.
    pub changes_with: Vec<PathBuf>,
}

/// The checkout of Kiln that holds the crate folder `krate`. `None` without git, outside a
/// checkout, and for sources unpacked inside another project's.
pub fn find(krate: &Path) -> Option<Checkout> {
    if git(krate, &["rev-parse", "--show-prefix"])? != "crates/kiln-build/" {
        return None;
    }
    let commit = git(krate, &["rev-parse", "HEAD"])?;
    // The branch's own file, for a checkout without a reflog.
    let branch = git(krate, &["symbolic-ref", "--quiet", "HEAD"]);
    let changes_with = ["HEAD", "logs/HEAD"]
        .into_iter()
        .chain(branch.as_deref())
        .filter_map(|name| git(krate, &["rev-parse", "--git-path", name]))
        .map(|path| krate.join(path))
        // Cargo would run the build script every time for a missing one.
        .filter(|path| path.exists())
        .collect();
    Some(Checkout {
        commit,
        changes_with,
    })
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git").current_dir(dir).args(args).output();
    let output = output.ok().filter(|output| output.status.success())?;
    Some(String::from_utf8(output.stdout).ok()?.trim().to_owned())
}
