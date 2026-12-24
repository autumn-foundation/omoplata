//! The daily workflow of `omo`, run on omoplata's own repository.
//!
//! The run imports this checkout's `HEAD`, lets two agents edit it at the same
//! time, lands both, bridges the result to git, pushes it, takes a commit back
//! from git and lands once more. A second landing queue, which refuses conflict
//! values, takes the same work as backports. Then a change goes out the way this
//! repository is developed (ADR-0037): on a pull request branch that gets a
//! commit from someone else and is squash merged.
//!
//! Git is the oracle. Every edit is also made in a plain directory, and
//! `git add -A` over that directory says which tree `omo` must produce. One
//! comparison of tree ids therefore covers content, executable bits, symlinks,
//! deletions and ignored files. Conflicts show up in the exit codes, because
//! `omo land` exits 3 if it carries any.

use std::path::{Path, PathBuf};

use smop::prelude::*;

use crate::ws;

/// The queue that refuses conflict values (the default for a registered queue).
const STRICT: &str = "strict";
/// The commit of the checkout under test, in the scratch git repository.
const START: &str = "refs/heads/main";
/// A line git writes around a conflict, and which our own tests and docs quote.
const MARKER: &str = "^(<<<<<<<|>>>>>>>)";

/// Build the debug `omo`, or take `omo`, and run the whole workflow with it on
/// the `HEAD` of `git`, by default this checkout.
pub fn run(omo: Option<PathBuf>, git: Option<&Path>) -> Result<()> {
    ensure!(
        cfg!(unix),
        "dogfood needs a filesystem with executable bits and symlinks"
    );
    let omo = match omo {
        Some(omo) => omo
            .canonicalize()
            .with_context(|| format!("no omo binary at {}", omo.display()))?,
        None => ws::build_debug_omo()?,
    };
    let source = match git {
        Some(git) => git
            .canonicalize()
            .with_context(|| format!("no git repository at {}", git.display()))?,
        None => ws::root(),
    };
    ensure!(
        source.join(".git").exists() || source.join("HEAD").exists(),
        "{} is not a git repository; name one with `--git`",
        source.display()
    );
    let dir = fs::temp_dir()?;
    workflow(&Run::new(dir.path(), omo, &source)?)?;
    println!("✓ dogfood: import, edit, land, backport, bridge, push and pull request branches all match git");
    Ok(())
}

fn workflow(run: &Run) -> Result<()> {
    let sample = Sample::find(&run.git)?;

    println!("== import the repository ==");
    run.omo(&["git", "import", &run.path("git")])?;
    // Cut a release line: land all of the repository, as it is, on a queue of
    // its own. A queue that starts empty has nothing to backport onto.
    run.omo(&["queue", "add", STRICT])?;
    run.checkout("cut", "trunk")?;
    run.land("cut", STRICT)?;
    let expected = run.dir.join("expected");
    run.git.export(START, &expected)?;

    println!("== two agents edit it at the same time ==");
    let alice = run.checkout("alice", "trunk")?;
    let bob = run.checkout("bob", "trunk")?;
    run.git.expect_same("a new workspace", START, &alice)?;
    alice_edits(&alice, &sample)?;
    alice_edits(&expected, &sample)?;
    bob_edits(&bob, &sample)?;
    bob_edits(&expected, &sample)?;
    run.expect_status("alice", &alice)?;
    run.expect_status("bob", &bob)?;

    println!("== land both on trunk, and backport both to a strict queue ==");
    for agent in ["alice", "bob"] {
        run.land(agent, "trunk")?;
        run.omo(&["backport", agent, "--to", STRICT])?;
    }
    run.omo(&["resolve", "list"])?;
    run.expect_landed("trunk", &expected)?;
    run.expect_landed(STRICT, &expected)?;
    let fresh = run.checkout("fresh", "trunk")?;
    let tree = run.git.tree_of(&expected)?;
    run.git.expect_same("a workspace on trunk", &tree, &fresh)?;

    println!("== publish, and take a commit back from git ==");
    run.publish()?;
    git_side_edits(&expected)?;
    let commit = run.git.commit(&expected, "refs/heads/omo/trunk")?;
    let to_main = format!("{commit}:{START}");
    run.git
        .run(&["push", "-q", &run.path("origin"), &to_main])?;
    run.omo(&["git", "fetch", &run.path("origin")])?;

    println!("== an agent edits and lands again ==");
    alice_edits_again(&alice)?;
    alice_edits_again(&expected)?;
    run.land("alice", "trunk")?;
    run.omo(&["resolve", "list"])?;
    run.expect_landed("trunk", &expected)?;
    run.publish()?;
    pull_requests(run, &expected)
}

/// Two changes go to pull request branches. The first gets a commit from
/// someone else and is squash merged; the second is brought up to date after.
fn pull_requests(run: &Run, expected: &Path) -> Result<()> {
    println!("== a change goes to a pull request branch ==");
    let carol = run.checkout("carol", "trunk")?;
    let dave = run.checkout("dave", "trunk")?;
    let git = run.path("git");
    let publish = |name: &str| {
        let args = ["-b", name, "--workspace", name, "-m", name];
        run.omo(&[&["git", "publish", &git], &args[..]].concat())
    };
    for dir in [&carol, expected] {
        fs::append(dir.join("README.md"), "From Carol.\n")?;
        fs::remove(dir.join("dogfood.bin"))?;
        set_executable(&dir.join("dogfood.sh"), true)?;
    }
    publish("carol")?;
    run.git
        .expect_same("the branch", "refs/heads/carol", expected)?;

    println!("== someone else commits to it, and it is squash merged ==");
    fs::write_string(expected.join("review.txt"), "From a reviewer.\n")?;
    let commit = run.git.commit(expected, "refs/heads/carol")?;
    run.git.run(&["update-ref", "refs/heads/carol", &commit])?;
    run.omo(&["git", "pull", &git, "-b", "carol", "--workspace", "carol"])?;
    run.git
        .expect_same("the workspace after a pull", &commit, &carol)?;
    let squashed = run.git.commit(expected, "refs/heads/omo/trunk")?;
    run.git.run(&["update-ref", START, &squashed])?;
    run.git.run(&["update-ref", "-d", "refs/heads/carol"])?;
    run.omo(&["git", "import", &git, "--trunk", START])?;

    println!("== the next change moves onto the new main ==");
    for dir in [&dave, expected] {
        let path = dir.join("Cargo.toml");
        let text = fs::read_string(&path)?;
        fs::write_string(&path, format!("# From Dave.\n{text}"))?;
    }
    run.omo(&["update", "--workspace", "dave"])?;
    let tree = run.git.tree_of(expected)?;
    run.git.expect_same("the updated workspace", &tree, &dave)?;
    publish("dave")?;
    run.git
        .expect_same("the next branch", "refs/heads/dave", expected)?;
    let range = format!("{START}..refs/heads/dave");
    let commits = run.git.lines(&["rev-list", &range])?;
    ensure!(
        commits.len() == 1,
        "the next pull request has {} commits, not only its own",
        commits.len()
    );
    run.git.run(&["fsck", "--strict", "--no-dangling"])
}

/// Files of the repository that the edits need, found so that the run does not
/// depend on their names.
#[derive(Debug)]
struct Sample {
    /// Files that hold conflict-marker lines as ordinary text.
    marker_text: Vec<String>,
    /// A file with the executable bit.
    executable: String,
}

impl Sample {
    fn find(git: &Git) -> Result<Self> {
        let marker_text = git
            .cmd(&["grep", "-lE", MARKER, START])
            .output_lines()
            .context("no file holds conflict-marker text, so false conflicts go untested")?
            .iter()
            .filter_map(|line| line.strip_prefix(START)?.strip_prefix(':'))
            .map(String::from)
            .collect();
        let executable = git
            .lines(&["ls-tree", "-r", START])?
            .iter()
            .find_map(|line| line.strip_prefix("100755 ")?.split_once('\t'))
            .map(|(_, path)| path.to_string())
            .context("no file is executable, so clearing the bit goes untested")?;
        Ok(Self {
            marker_text,
            executable,
        })
    }
}

/// Edit, add, move and delete files, change kinds, and leave build output.
fn alice_edits(dir: &Path, sample: &Sample) -> Result<()> {
    for file in &sample.marker_text {
        let path = dir.join(file);
        let text = fs::read_string(&path)?;
        let (first, rest) = text.split_once('\n').unwrap_or((&text, ""));
        fs::write_string(&path, format!("{first}\n// alice\n{rest}"))?;
    }
    fs::remove(dir.join("LICENSE"))?;
    fs::rename(dir.join("CLAUDE.md"), dir.join("docs/CLAUDE.md"))?;

    fs::write_string(dir.join("dogfood.sh"), "#!/bin/sh\necho woof\n")?;
    set_executable(&dir.join("dogfood.sh"), true)?;
    set_executable(&dir.join(&sample.executable), false)?;
    symlink("docs/user-guide.md", &dir.join("guide"))?;
    symlink("docs", &dir.join("manual"))?;
    symlink("no/such/file", &dir.join("dangling"))?;

    fs::write_with_parents(dir.join("target/debug/dogfood"), "build output\n")?;
    fs::write_string(dir.join("crates/dogfood.pdb"), "debug info\n")
}

/// Edit the other end of the files Alice edits, and delete a directory.
fn bob_edits(dir: &Path, sample: &Sample) -> Result<()> {
    for file in &sample.marker_text {
        fs::append(dir.join(file), "// bob\n")?;
    }
    fs::remove(dir.join("docs/adr"))?;
    fs::write_bytes(dir.join("dogfood.bin"), [0u8, 159, 146, 150])
}

/// What someone who only uses git commits on top of the bridged trunk.
fn git_side_edits(dir: &Path) -> Result<()> {
    fs::append(dir.join("README.md"), "From git.\n")?;
    fs::remove(dir.join("manual"))
}

/// Change the kinds that the first landing introduced.
fn alice_edits_again(dir: &Path) -> Result<()> {
    set_executable(&dir.join("dogfood.sh"), false)?;
    fs::remove(dir.join("guide"))?;
    symlink("README.md", &dir.join("guide"))?;
    fs::remove(dir.join("dangling"))
}

/// One run: the binary under test, an omo repository, the git repository it is
/// bridged with, and a git remote. Both git repositories are bare.
struct Run {
    dir: PathBuf,
    omo: PathBuf,
    git: Git,
    origin: Git,
}

impl Run {
    /// Start both git repositories from one commit without parents that holds
    /// the files of `source`'s `HEAD`. The CI checkout is shallow, and
    /// `omo git fetch` does not read from shallow repositories.
    fn new(dir: &Path, omo: PathBuf, source: &Path) -> Result<Self> {
        let source = format!("file://{}", source.display());
        let run = Self {
            dir: dir.to_path_buf(),
            omo,
            git: Git::init(dir.join("git"))?,
            origin: Git::init(dir.join("origin"))?,
        };
        let shallow = Git::init(dir.join("source"))?;
        shallow.run(&["fetch", "-q", "--depth=1", &source, "HEAD"])?;
        let start = shallow
            .cmd(&["commit-tree", "FETCH_HEAD^{tree}", "-m", "Start"])
            .output()?;
        let to_main = format!("{}:{START}", start.trim());
        for repo in ["git", "origin"] {
            shallow.run(&["push", "-q", &run.path(repo), &to_main])?;
        }
        sh::cmd(&run.omo)
            .arg("init")
            .arg(run.dir.join("repo"))
            .echo()
            .run()?;
        Ok(run)
    }

    fn path(&self, name: &str) -> String {
        self.dir.join(name).display().to_string()
    }

    /// Run `omo <args>` on the repository. Any exit code but 0 is a failure;
    /// 3 means that conflict values are present.
    fn omo(&self, args: &[&str]) -> Result<String> {
        let out = sh::cmd(&self.omo)
            .args(args)
            .args(["--repo", &self.path("repo")])
            .echo()
            .capture()?;
        ensure!(
            out.success(),
            "`omo {}` exited {}\n{}{}",
            args.join(" "),
            out.code(),
            out.stdout(),
            out.stderr()
        );
        Ok(out.stdout().to_string())
    }

    fn checkout(&self, name: &str, from: &str) -> Result<PathBuf> {
        let dir = self.path(name);
        self.omo(&["workspace", "add", name, &dir, "--from", from])?;
        Ok(dir.into())
    }

    fn land(&self, agent: &str, queue: &str) -> Result<()> {
        self.omo(&["submit", agent, "--title", agent, &format!("ws/{agent}")])?;
        self.omo(&["land", agent, "--queue", queue])?;
        Ok(())
    }

    /// `omo status` lists the files that git sees changed since the import.
    fn expect_status(&self, name: &str, workspace: &Path) -> Result<()> {
        let out = sh::cmd(&self.omo)
            .arg("status")
            .arg(self.dir.join("repo"))
            .args(["--workspace", name])
            .echo()
            .output()?;
        let tree = self.git.tree_of(workspace)?;
        let mut expected = self.git.lines(&[
            "diff-tree",
            "-r",
            "--no-renames",
            "--name-status",
            START,
            &tree,
        ])?;
        expected.sort();
        let actual = status_changes(&out);
        let missing = only_in(&expected, &actual);
        let extra = only_in(&actual, &expected);
        ensure!(
            missing.is_empty() && extra.is_empty(),
            "`omo status` for {name} differs from git\nnot listed: {missing:?}\nwrongly listed: {extra:?}"
        );
        Ok(())
    }

    /// Bridge `queue` to git and compare the branch with the `expected` files.
    fn expect_landed(&self, queue: &str, expected: &Path) -> Result<()> {
        self.omo(&["git", "bridge", &self.path("git"), "--queue", queue])?;
        let branch = format!("refs/heads/omo/{queue}");
        self.git
            .expect_same(&format!("the bridged {queue}"), &branch, expected)
    }

    /// Push the bridged trunk to the remote, and have git check what arrived.
    fn publish(&self) -> Result<()> {
        sh::cmd(&self.omo)
            .args(["git", "push", &self.path("origin")])
            .arg(format!("omo/trunk:{START}"))
            .args(["--from", &self.path("git")])
            .echo()
            .run()?;
        let pushed = self.origin.lines(&["rev-parse", START])?;
        let bridged = self.git.lines(&["rev-parse", "refs/heads/omo/trunk"])?;
        ensure!(
            pushed == bridged,
            "the remote is at {pushed:?}, not at the bridged {bridged:?}"
        );
        self.origin.run(&["fsck", "--strict", "--no-dangling"])
    }
}

/// A bare git repository, driven without the caller's settings and without the
/// variables git sets for a hook.
struct Git {
    repo: PathBuf,
}

impl Git {
    fn init(repo: PathBuf) -> Result<Self> {
        fs::create_dir_all(&repo)?;
        let git = Self { repo };
        git.run(&["init", "-q", "--bare"])?;
        git.run(&["symbolic-ref", "HEAD", START])?;
        Ok(git)
    }

    fn cmd(&self, args: &[&str]) -> sh::CommandBuilder {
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

    fn run(&self, args: &[&str]) -> Result<()> {
        self.cmd(args).run()
    }

    fn lines(&self, args: &[&str]) -> Result<Vec<String>> {
        self.cmd(args).output_lines()
    }

    /// `git <args>` over the files in `dir`, with an index of its own.
    fn over(&self, dir: &Path, args: &[&str]) -> sh::CommandBuilder {
        self.cmd(args)
            .dir(dir)
            .env("GIT_WORK_TREE", dir)
            .env("GIT_INDEX_FILE", self.repo.join("dogfood-index"))
    }

    /// Write the files of `rev` to the new directory `dir`.
    fn export(&self, rev: &str, dir: &Path) -> Result<()> {
        fs::create_dir_all(dir)?;
        self.over(dir, &["read-tree", rev]).run()?;
        self.over(dir, &["checkout-index", "-a"]).run()
    }

    /// The tree git records for the files in `dir`, less the ignored ones.
    fn tree_of(&self, dir: &Path) -> Result<String> {
        self.over(dir, &["read-tree", "--empty"]).run()?;
        self.over(dir, &["add", "-A"]).run()?;
        Ok(self.over(dir, &["write-tree"]).output()?.trim().to_string())
    }

    /// Commit the files in `dir` on top of `parent`, and return the commit.
    fn commit(&self, dir: &Path, parent: &str) -> Result<String> {
        let tree = self.tree_of(dir)?;
        let args = ["commit-tree", &tree, "-p", parent, "-m", "From git"];
        Ok(self.cmd(&args).output()?.trim().to_string())
    }

    /// Fail, naming every file that differs, unless `rev` holds what git
    /// records for the files in `dir`. `what` names the side `omo` produced.
    fn expect_same(&self, what: &str, rev: &str, dir: &Path) -> Result<()> {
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

/// The `A`, `M` and `D` lines of `omo status` as git's `--name-status` lines.
fn status_changes(status: &str) -> Vec<String> {
    status
        .lines()
        .filter_map(|line| {
            let (letter, path) = line.strip_prefix("  ")?.split_once(' ')?;
            // The kind follows the path: `M run.sh (exec to blob)`.
            let path = match path.rsplit_once(" (") {
                Some((path, kind)) if kind.ends_with(')') => path,
                _ => path,
            };
            matches!(letter, "A" | "M" | "D").then(|| format!("{letter}\t{path}"))
        })
        .collect()
}

/// The items of `a` that are not in `b`.
fn only_in<'a>(a: &'a [String], b: &[String]) -> Vec<&'a str> {
    a.iter()
        .filter(|item| !b.contains(item))
        .map(String::as_str)
        .collect()
}

#[cfg(unix)]
fn set_executable(path: &Path, executable: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if executable { 0o755 } else { 0o644 };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .with_context(|| format!("cannot change the mode of {}", path.display()))
}

#[cfg(unix)]
fn symlink(target: &str, link: &Path) -> Result<()> {
    std::os::unix::fs::symlink(target, link)
        .with_context(|| format!("cannot create the symlink {}", link.display()))
}

// `run` refuses to start on other systems; these let the crate build there.
#[cfg(not(unix))]
fn set_executable(_: &Path, _: bool) -> Result<()> {
    bail!("no executable bits on this system")
}

#[cfg(not(unix))]
fn symlink(_: &str, _: &Path) -> Result<()> {
    bail!("no portable symlinks on this system")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A committed tree with an executable, marker text and ignored output.
    fn repo() -> (fs::TempDir, Git, PathBuf) {
        let dir = fs::temp_dir().unwrap();
        let git = Git::init(dir.path().join("git")).unwrap();
        let files = dir.path().join("files");
        fs::write_with_parents(files.join("docs/guide.md"), "a\n<<<<<<< ours\n").unwrap();
        fs::write_string(files.join("run it.sh"), "#!/bin/sh\n").unwrap();
        set_executable(&files.join("run it.sh"), true).unwrap();
        fs::write_string(files.join(".gitignore"), "target\n").unwrap();
        let tree = git.tree_of(&files).unwrap();
        let commit = git
            .cmd(&["commit-tree", &tree, "-m", "start"])
            .output()
            .unwrap();
        git.run(&["update-ref", START, commit.trim()]).unwrap();
        (dir, git, files)
    }

    fn difference(git: &Git, files: &Path) -> String {
        let err = git.expect_same("it", START, files).unwrap_err();
        err.to_string()
    }

    #[test]
    fn the_sample_is_found_by_content_and_mode() {
        let (_dir, git, _) = repo();
        let sample = Sample::find(&git).unwrap();
        assert_eq!(sample.marker_text, ["docs/guide.md"]);
        assert_eq!(sample.executable, "run it.sh");
    }

    #[test]
    fn an_export_is_the_same_and_ignored_files_do_not_count() {
        let (dir, git, _) = repo();
        let out = dir.path().join("out");
        git.export(START, &out).unwrap();
        fs::write_with_parents(out.join("target/junk"), "x").unwrap();
        git.expect_same("it", START, &out).unwrap();
    }

    #[test]
    fn modes_symlinks_and_deletions_are_differences() {
        let (_dir, git, files) = repo();
        set_executable(&files.join("run it.sh"), false).unwrap();
        assert!(difference(&git, &files).contains(":100644 100755"));
        set_executable(&files.join("run it.sh"), true).unwrap();
        git.expect_same("it", START, &files).unwrap();

        symlink("nowhere", &files.join("link")).unwrap();
        assert!(difference(&git, &files).contains(":120000 000000"));
        fs::remove(files.join("link")).unwrap();

        fs::remove(files.join("docs")).unwrap();
        let text = difference(&git, &files);
        assert!(text.contains("1 file(s)") && text.contains("docs/guide.md"));
    }

    #[test]
    fn status_lines_read_like_name_status() {
        let status = "On omoplata repository at /r\n\nworkspace a (change ws/a)\n\
                      base: trunk now\n  A new file (exec)\n  M b (exec to blob)\n  \
                      D docs/c\n3 changed file(s)\n";
        assert_eq!(status_changes(status), ["A\tnew file", "M\tb", "D\tdocs/c"]);
    }

    #[test]
    fn only_in_keeps_what_the_other_side_lacks() {
        let (a, b) = (["x".to_string(), "y".into()], ["y".to_string()]);
        assert_eq!(only_in(&a, &b), ["x"]);
        assert_eq!(only_in(&b, &a), [] as [&str; 0]);
    }
}
