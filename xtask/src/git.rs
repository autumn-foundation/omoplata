//! Git as the oracle for what `omo` must produce, and the file kinds it records.

use std::path::{Path, PathBuf};

use smop::prelude::*;

/// The branch a scratch repository starts on.
pub const START: &str = "refs/heads/main";

/// A bare git repository, driven without the caller's settings and without the
/// variables git sets for a hook.
pub struct Git {
    pub repo: PathBuf,
}

impl Git {
    pub fn init(repo: PathBuf) -> Result<Self> {
        fs::create_dir_all(&repo)?;
        let git = Self { repo };
        git.run(&["init", "-q", "--bare"])?;
        git.take_files_as_they_are()?;
        git.run(&["symbolic-ref", "HEAD", START])?;
        Ok(git)
    }

    /// Clone the branches and tags of `url`, with all of their history and no
    /// other objects.
    pub fn clone(url: &str, repo: PathBuf) -> Result<Self> {
        sh::cmd("git")
            .args(["clone", "-q", "--bare", "--no-local", url])
            .arg(&repo)
            .run()?;
        let git = Self { repo };
        git.take_files_as_they_are()?;
        Ok(git)
    }

    /// Ignore a repository's own line-ending and filter attributes: omo records
    /// the bytes on disk, so git must too.
    fn take_files_as_they_are(&self) -> Result<()> {
        fs::write_with_parents(
            self.repo.join("info/attributes"),
            "* -text -ident -filter -working-tree-encoding\n",
        )
    }

    pub fn cmd(&self, args: &[&str]) -> sh::CommandBuilder {
        let mut cmd = sh::cmd("git")
            .dir(&self.repo)
            .env("GIT_DIR", &self.repo)
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE");
        for setting in [
            "core.autocrlf=false",
            "core.excludesFile=/dev/null",
            "core.quotePath=false",
            "user.name=dogfood",
            "user.email=dogfood@localhost",
            "commit.gpgSign=false",
            "push.negotiate=false",
        ] {
            cmd = cmd.args(["-c", setting]);
        }
        cmd.args(args)
    }

    pub fn run(&self, args: &[&str]) -> Result<()> {
        self.cmd(args).run()
    }

    pub fn lines(&self, args: &[&str]) -> Result<Vec<String>> {
        self.cmd(args).output_lines()
    }

    /// `git <args>` over the files in `dir`, with an index of its own.
    pub fn over(&self, dir: &Path, args: &[&str]) -> sh::CommandBuilder {
        self.over_index(dir, "scratch-index", args)
    }

    /// `git <args>` over the files in `dir`, with the index `index`.
    pub fn over_index(&self, dir: &Path, index: &str, args: &[&str]) -> sh::CommandBuilder {
        self.cmd(args)
            .dir(dir)
            .env("GIT_WORK_TREE", dir)
            .env("GIT_INDEX_FILE", self.repo.join(index))
    }

    /// Write the files of `rev` to the new directory `dir`.
    pub fn export(&self, rev: &str, dir: &Path) -> Result<()> {
        fs::create_dir_all(dir)?;
        self.over(dir, &["read-tree", rev]).run()?;
        self.over(dir, &["checkout-index", "-a"]).run()
    }

    /// The tree git records for the files in `dir`, less the ignored ones.
    pub fn tree_of(&self, dir: &Path) -> Result<String> {
        self.over(dir, &["read-tree", "--empty"]).run()?;
        self.over(dir, &["add", "-A"]).run()?;
        Ok(self.over(dir, &["write-tree"]).output()?.trim().to_string())
    }

    /// Commit the files in `dir` on top of `parent`, and return the commit.
    pub fn commit(&self, dir: &Path, parent: &str) -> Result<String> {
        let tree = self.tree_of(dir)?;
        let args = ["commit-tree", &tree, "-p", parent, "-m", "From git"];
        Ok(self.cmd(&args).output()?.trim().to_string())
    }

    /// Fail, naming every file that differs, unless `rev` holds what git
    /// records for the files in `dir`. `what` names the side `omo` produced.
    pub fn expect_same(&self, what: &str, rev: &str, dir: &Path) -> Result<()> {
        let tree = self.tree_of(dir)?;
        let diff = self.lines(&["diff-tree", "-r", "--no-renames", &tree, rev])?;
        ensure!(
            diff.is_empty(),
            "{what} differs from git in {} file(s):\n{}",
            diff.len(),
            diff.join("\n")
        );
        Ok(())
    }
}

#[cfg(unix)]
pub fn set_executable(path: &Path, executable: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if executable { 0o755 } else { 0o644 };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .with_context(|| format!("cannot change the mode of {}", path.display()))
}

#[cfg(unix)]
pub fn symlink(target: &str, link: &Path) -> Result<()> {
    std::os::unix::fs::symlink(target, link)
        .with_context(|| format!("cannot create the symlink {}", link.display()))
}

// The tasks that need these refuse to start on other systems.
#[cfg(not(unix))]
pub fn set_executable(_: &Path, _: bool) -> Result<()> {
    bail!("no executable bits on this system")
}

#[cfg(not(unix))]
pub fn symlink(_: &str, _: &Path) -> Result<()> {
    bail!("no portable symlinks on this system")
}
