//! Real repositories, taken from git to `omo` and back.
//!
//! Three trips per repository, each judged by git:
//!
//! 1. **Export.** All history goes through `omo git export`. The result must
//!    have the same refs and the same objects.
//! 2. **Checkout.** Workspaces started from imported refs must hold the files
//!    git has there.
//! 3. **Replay.** The newest commits are made again as edits in a workspace,
//!    landed one by one and bridged. Each bridged commit must have the tree of
//!    the original.

use std::path::{Path, PathBuf};

use smop::prelude::*;

use crate::findings::{self, Finding};
use crate::git::{Git, START};
use crate::ws;

/// What runs by default, next to this repository. Between them they have
/// thousands of commits, merges, signed tags, executables and non-ASCII names.
/// Not on GitHub, so that a nightly run needs no token for them.
const REPOS: &[&str] = &[
    "https://gitlab.com/psmisc/psmisc.git",
    "https://gitlab.com/cryptsetup/cryptsetup.git",
    "https://gitlab.com/openconnect/openconnect.git",
    "https://gitlab.com/fdroid/fdroidserver.git",
];
/// How many tags to check out in each repository, next to its `HEAD`.
const TAGS: usize = 5;

#[derive(Debug, Args)]
pub struct Options {
    /// Test this `omo` binary instead of building one.
    #[arg(long)]
    omo: Option<PathBuf>,
    /// A repository to use instead of the default ones: a URL or a path.
    /// Repeatable.
    #[arg(long, value_name = "URL")]
    repo: Vec<String>,
    /// Use only the history of this commit, as a finding names it.
    #[arg(long, value_name = "COMMIT", requires = "repo")]
    at: Option<String>,
    /// How many commits to replay in each repository.
    #[arg(long, default_value_t = 100)]
    commits: usize,
    /// Where to write findings. Default: `target/findings`.
    #[arg(long, value_name = "DIR")]
    findings: Option<PathBuf>,
}

pub fn run(options: &Options) -> Result<()> {
    ensure!(
        cfg!(unix),
        "round-trip needs a filesystem with executable bits and symlinks"
    );
    let omo = ws::omo_or_build(options.omo.as_deref(), ws::build_checked_omo)?;
    let mut urls = options.repo.clone();
    if urls.is_empty() {
        urls.push(ws::root().display().to_string());
        urls.extend(REPOS.iter().map(ToString::to_string));
    }
    let dir = options
        .findings
        .clone()
        .unwrap_or_else(findings::default_dir);

    let trip = |url: &String| -> Result<bool> {
        let Some(wrong) = round_trip(&omo, url, options)? else {
            return Ok(true);
        };
        let finding = wrong.finding(url, options.commits);
        let path = finding.save(&dir)?;
        println!("✗ {url}: {}\n  {}", finding.title, path.display());
        Ok(false)
    };
    // Collected so that every thread starts before the first is waited for.
    #[allow(clippy::needless_collect)]
    let results: Vec<Result<bool>> = std::thread::scope(|scope| {
        let trips: Vec<_> = urls.iter().map(|url| scope.spawn(|| trip(url))).collect();
        trips
            .into_iter()
            .map(|t| t.join().unwrap_or_else(|_| Err(anyhow!("a trip panicked"))))
            .collect()
    });
    // A repository that cannot be cloned must not hide what the others found.
    let mut failed = 0;
    for (url, result) in urls.iter().zip(results) {
        match result {
            Ok(true) => {}
            Ok(false) => failed += 1,
            Err(err) => {
                println!("✗ {url}: could not run: {err:#}");
                failed += 1;
            }
        }
    }
    ensure!(
        failed == 0,
        "{failed} of {} repositories failed",
        urls.len()
    );
    println!("✓ round-trip: {} repositories match git", urls.len());
    Ok(())
}

/// A trip that did not end where it began.
#[derive(Debug)]
struct Wrong {
    kind: &'static str,
    detail: String,
    /// The commit that shows it.
    at: String,
}

impl Wrong {
    fn finding(&self, url: &str, commits: usize) -> Finding {
        let mut detail: Vec<&str> = self.detail.lines().take(200).collect();
        if detail.len() == 200 {
            detail.push("…");
        }
        Finding {
            title: format!("Round trip of {}: {}", name(url), self.kind),
            body: format!(
                "`cargo xtask round-trip` took {url} from git to `omo` and back, and git \
                 disagrees with the result.\n\n```\n{}\n```\n\nReplay it:\n\n\
                 ```sh\ncargo xtask round-trip --repo {url} --at {} --commits {commits}\n```\n\n\
                 If that passes, the cause is on another branch: leave out `--at`.\n",
                detail.join("\n"),
                self.at
            ),
        }
    }
}

/// The last part of a repository's URL or path, without `.git`.
fn name(url: &str) -> &str {
    let url = url.trim_end_matches('/');
    let last = url.rsplit('/').next().unwrap_or(url);
    last.strip_suffix(".git").unwrap_or(last)
}

type Trip = Result<Option<Wrong>>;

fn round_trip(omo: &Path, url: &str, options: &Options) -> Trip {
    let dir = fs::temp_dir()?;
    let source = Git::clone(url, dir.path().join("source"))?;
    if let Some(at) = &options.at {
        only_commit(&source, at)?;
    }
    let head = source.cmd(&["rev-parse", "HEAD^{commit}"]).output()?;
    let trips = Trips {
        omo,
        dir: dir.path(),
        source,
        head: head.trim().to_string(),
    };
    if let Some(wrong) = trips.export()? {
        return Ok(Some(wrong));
    }
    println!("✓ {url}: export");
    if let Some(wrong) = trips.checkout()? {
        return Ok(Some(wrong));
    }
    println!("✓ {url}: checkout");
    let (replayed, wrong) = trips.replay(options.commits)?;
    if wrong.is_none() {
        println!("✓ {url}: replay of {replayed} commits");
    }
    Ok(wrong)
}

/// Leave one branch, at `commit`, and only the objects it needs. (`omo git
/// export` compares all objects, so it reports a leftover as a difference.)
fn only_commit(git: &Git, commit: &str) -> Result<()> {
    let refs = git.lines(&["for-each-ref", "--format=%(refname)"])?;
    git.run(&["update-ref", "--no-deref", "HEAD", commit])?;
    for name in refs {
        git.run(&["update-ref", "-d", &name])?;
    }
    git.run(&["update-ref", START, commit])?;
    git.run(&["symbolic-ref", "HEAD", START])?;
    git.run(&["repack", "-a", "-d", "-q"])?;
    git.run(&["prune", "--expire=now"])
}

struct Trips<'a> {
    omo: &'a Path,
    dir: &'a Path,
    source: Git,
    head: String,
}

impl Trips<'_> {
    /// Run `omo <args>` in the scratch directory; `Err` holds what it printed.
    fn omo(&self, args: &[&str]) -> Result<std::result::Result<(), String>> {
        let out = sh::cmd(self.omo).args(args).dir(self.dir).capture()?;
        Ok(if out.success() {
            Ok(())
        } else {
            Err(format!(
                "omo {} exited {}\n{}",
                args.join(" "),
                out.code(),
                out.stderr()
            ))
        })
    }

    fn wrong(&self, kind: &'static str, detail: impl Into<String>) -> Wrong {
        Wrong {
            kind,
            detail: detail.into(),
            at: self.head.clone(),
        }
    }

    fn export(&self) -> Trip {
        if let Err(err) = self.omo(&["git", "export", "source", "exported"])? {
            return Ok(Some(self.wrong("omo cannot export a repository", err)));
        }
        let exported = Git {
            repo: self.dir.join("exported"),
        };
        for (kind, args) in [
            (
                "an exported repository has other refs",
                &["for-each-ref", "--format=%(objectname) %(refname)"][..],
            ),
            (
                "an exported repository has other objects",
                &["rev-list", "--objects", "--no-object-names", "--all"][..],
            ),
        ] {
            let (mut before, mut after) = (self.source.lines(args)?, exported.lines(args)?);
            before.sort();
            after.sort();
            if before != after {
                return Ok(Some(self.wrong(kind, first_differences(&before, &after))));
            }
        }
        // `rev-list` trusts the names of blobs; fsck hashes them again.
        let fsck = exported
            .cmd(&["fsck", "--full", "--no-dangling"])
            .capture()?;
        let corrupt = ["hash mismatch", "corrupt", "missing", "hash-path mismatch"];
        let lines = fsck.stderr().lines().chain(fsck.stdout().lines());
        let bad: Vec<&str> = lines
            .filter(|line| corrupt.iter().any(|word| line.contains(word)))
            .collect();
        Ok((!bad.is_empty())
            .then(|| self.wrong("an exported repository is corrupt", bad.join("\n"))))
    }

    /// Start workspaces from imported refs, and compare the files with git.
    fn checkout(&self) -> Trip {
        self.omo(&["init", "all"])?.map_err(|err| anyhow!(err))?;
        if let Err(err) = self.omo(&["git", "import", "source", "--repo", "all"])? {
            return Ok(Some(self.wrong("omo cannot import a repository", err)));
        }
        let tags = self
            .source
            .lines(&["for-each-ref", "--format=%(refname)", "refs/tags"])?;
        let every = tags.len().div_ceil(TAGS).max(1);
        let mut refs = vec!["HEAD".to_string()];
        refs.extend(tags.into_iter().step_by(every));
        for (n, name) in refs.iter().enumerate() {
            // A tag can name a tree or a blob; there is no commit to check out.
            let commit = format!("{name}^{{commit}}");
            let commit = self.source.cmd(&["rev-parse", "-q", "--verify", &commit]);
            let commit = commit.capture()?;
            if !commit.success() {
                continue;
            }
            let at = commit.stdout().trim().to_string();
            let from = format!("git/{}", name.strip_prefix("refs/").unwrap_or(name));
            let dir = format!("checkout-{n}");
            let args = [
                "workspace",
                "add",
                &dir,
                &dir,
                "--from",
                &from,
                "--repo",
                "all",
            ];
            if let Err(detail) = self.omo(&args)? {
                let kind = "omo cannot check out an imported ref";
                return Ok(Some(Wrong { kind, detail, at }));
            }
            let dir = self.dir.join(dir);
            // Forced: git history can hold files that its own rules ignore.
            self.source.over(&dir, &["read-tree", "--empty"]).run()?;
            self.source.over(&dir, &["add", "-A", "-f"]).run()?;
            let tree = self.source.over(&dir, &["write-tree"]).output()?;
            let diff = difference(&self.source, &at, tree.trim())?;
            fs::remove(&dir)?;
            if !diff.is_empty() {
                return Ok(Some(Wrong {
                    kind: "a checkout differs from git",
                    detail: format!("{name}, from git to omo:\n{diff}"),
                    at,
                }));
            }
        }
        Ok(None)
    }

    /// Make the newest commits again in a workspace, land each, and bridge them.
    /// Returns how many there were.
    fn replay(&self, commits: usize) -> Result<(usize, Option<Wrong>)> {
        let count = format!("-n{}", commits + 1);
        let mut commits = self
            .source
            .lines(&["rev-list", "--first-parent", &count, "HEAD"])?;
        commits.reverse();
        let (start, commits) = commits.split_first().context("no commits")?;

        // Start from a commit without history: the other trips covered it.
        let replayed = Git::init(self.dir.join("replayed"))?;
        let tree = format!("{start}^{{tree}}");
        let root = self
            .source
            .cmd(&["commit-tree", &tree, "-m", "Start"])
            .output()?;
        let to_main = format!("{}:{START}", root.trim());
        let url = replayed.repo.display().to_string();
        self.source.run(&["push", "-q", &url, &to_main])?;
        let setup: [&[&str]; 3] = [
            &["init", "one"],
            &["git", "import", "replayed", "--repo", "one"],
            &[
                "workspace",
                "add",
                "w",
                "w",
                "--from",
                "trunk",
                "--repo",
                "one",
            ],
        ];
        for args in setup {
            self.omo(args)?.map_err(|err| anyhow!(err))?;
        }

        // `files` is git's index for the workspace, `expected` the one that says
        // what omo records: tracked files, and new ones that are not ignored.
        let files = self.dir.join("w");
        let on = |index, args: &[&str]| self.source.over_index(&files, index, args);
        on("files", &["read-tree", start]).run()?;
        on("expected", &["read-tree", start]).run()?;
        let mut expected = Vec::new();
        for commit in commits {
            on("files", &["read-tree", "--reset", "-u", commit]).run()?;
            on("expected", &["add", "-A"]).run()?;
            let tree = on("expected", &["write-tree"]).output()?;
            expected.push((commit.clone(), tree.trim().to_string()));
            let steps: [&[&str]; 2] = [
                &["submit", commit, "--title", commit, "ws/w", "--repo", "one"],
                &["land", commit, "--repo", "one"],
            ];
            for args in steps {
                if let Err(detail) = self.omo(args)? {
                    let (kind, at) = ("omo cannot land a replayed commit", commit.clone());
                    return Ok((0, Some(Wrong { kind, detail, at })));
                }
            }
        }
        if let Err(err) = self.omo(&["git", "bridge", "replayed", "--repo", "one"])? {
            let wrong = self.wrong("omo cannot bridge replayed commits", err);
            return Ok((0, Some(wrong)));
        }
        let wrong = self.compare_replay(&replayed, start, &expected)?;
        Ok((expected.len(), wrong))
    }

    /// Compare the trees of the bridged commits with `expected`, in order.
    fn compare_replay(&self, git: &Git, start: &str, expected: &[(String, String)]) -> Trip {
        let branch = "refs/heads/omo/trunk";
        let bridged = git.lines(&["log", "--first-parent", "--reverse", "--format=%T", branch])?;
        let start = self
            .source
            .cmd(&["rev-parse", &format!("{start}^{{tree}}")])
            .output()?;
        // A commit that changes no file makes no landing to bridge.
        let mut wanted = vec![("", start.trim())];
        for (commit, tree) in expected {
            if wanted.last().is_none_or(|(_, last)| last != tree) {
                wanted.push((commit, tree));
            }
        }
        for (n, (commit, tree)) in wanted.iter().enumerate() {
            let actual = bridged.get(n).map_or("", String::as_str);
            if actual == *tree {
                continue;
            }
            let detail = if actual.is_empty() {
                format!("{commit} is missing from the bridged branch")
            } else {
                // The expected tree is only in the source.
                let url = self.source.repo.display().to_string();
                git.run(&["fetch", "-q", &url, tree]).ok();
                let diff = difference(git, tree, actual)?;
                format!("{commit}, from git to omo:\n{diff}")
            };
            return Ok(Some(Wrong {
                kind: "a replayed commit has other files",
                detail,
                at: (*commit).to_string(),
            }));
        }
        Ok((bridged.len() != wanted.len()).then(|| {
            let detail = format!("{} commits, not {}", bridged.len(), wanted.len());
            self.wrong("the bridged branch has extra commits", detail)
        }))
    }
}

/// How the trees `from` and `to` differ, one file a line.
fn difference(git: &Git, from: &str, to: &str) -> Result<String> {
    let args = ["diff-tree", "-r", "--no-renames", from, to];
    Ok(git.lines(&args)?.join("\n"))
}

/// The first few items that only one of two sorted lists has.
fn first_differences(before: &[String], after: &[String]) -> String {
    let only = |sign, a: &[String], b: &[String]| -> Vec<String> {
        a.iter()
            .filter(|item| b.binary_search(item).is_err())
            .take(20)
            .map(|item| format!("{sign}{item}"))
            .collect()
    };
    [only('-', before, after), only('+', after, before)]
        .concat()
        .join("\n")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::git::set_executable;

    /// A repository with `n` commits, each adding a file.
    fn history(dir: &Path, n: usize) -> (Git, Vec<String>) {
        let git = Git::init(dir.join("source")).unwrap();
        let files = dir.join("files");
        let mut commits: Vec<String> = Vec::new();
        for i in 0..n {
            fs::write_with_parents(files.join(format!("f{i}")), "x\n").unwrap();
            let tree = git.tree_of(&files).unwrap();
            let mut args = vec!["commit-tree", &tree, "-m", "c"];
            if let Some(parent) = commits.last() {
                args.extend(["-p", parent]);
            }
            let commit = git.cmd(&args).output().unwrap();
            commits.push(commit.trim().to_string());
        }
        git.run(&["update-ref", START, &commits[n - 1]]).unwrap();
        (git, commits)
    }

    fn trips(dir: &Path, source: Git) -> Trips<'_> {
        Trips {
            omo: Path::new("omo"),
            dir,
            source,
            head: "head".into(),
        }
    }

    #[test]
    fn a_replay_command_names_the_repository_and_commit() {
        let wrong = Wrong {
            kind: "a checkout differs from git",
            detail: "line\n".repeat(500),
            at: "abc".into(),
        };
        let finding = wrong.finding("https://localhost/x/tool.git/", 7);
        assert_eq!(
            finding.title,
            "Round trip of tool: a checkout differs from git"
        );
        assert!(finding.body.contains("--at abc --commits 7"));
        assert!(finding.body.lines().count() < 230);
    }

    #[test]
    fn a_clone_cut_to_one_commit_has_only_its_history() {
        let dir = fs::temp_dir().unwrap();
        let (source, commits) = history(dir.path(), 3);
        let url = source.repo.display().to_string();
        let clone = Git::clone(&url, dir.path().join("clone")).unwrap();
        only_commit(&clone, &commits[1]).unwrap();
        let count = |args: &[&str]| clone.lines(args).unwrap().len();
        assert_eq!(count(&["rev-list", "--all"]), 2);
        // Two commits, two trees and the one blob they share.
        let all = ["cat-file", "--batch-all-objects", "--batch-check"];
        assert_eq!(count(&all), 5);
    }

    #[test]
    fn a_replay_is_compared_commit_by_commit() {
        let dir = fs::temp_dir().unwrap();
        let (source, commits) = history(dir.path(), 3);
        let tree = |commit: &str| {
            let rev = format!("{commit}^{{tree}}");
            let tree = source.cmd(&["rev-parse", &rev]).output().unwrap();
            tree.trim().to_string()
        };
        let mut expected: Vec<(String, String)> = commits[1..]
            .iter()
            .map(|commit| (commit.clone(), tree(commit)))
            .collect();
        // A commit without changes has no bridged one.
        expected.insert(1, ("empty".into(), tree(&commits[1])));
        let branch = "refs/heads/omo/trunk";
        source.run(&["update-ref", branch, &commits[2]]).unwrap();
        let bridged = Git {
            repo: source.repo.clone(),
        };
        let trips = trips(dir.path(), source);
        let compare = |expected: &[(String, String)]| {
            trips
                .compare_replay(&bridged, &commits[0], expected)
                .unwrap()
        };
        assert!(compare(&expected).is_none());

        let extra = compare(&expected[..2]).unwrap();
        assert!(extra.kind.contains("extra commits"), "{extra:?}");

        // The same files, one of them executable.
        let files = dir.path().join("files");
        set_executable(&files.join("f0"), true).unwrap();
        expected[2].1 = bridged.tree_of(&files).unwrap();
        let wrong = compare(&expected).unwrap();
        assert_eq!(wrong.at, commits[2]);
        assert!(wrong.detail.contains(":100755 100644"), "{wrong:?}");

        expected.push(("later".into(), "0".repeat(40)));
        expected[2].1 = trips.source.tree_of(&files).unwrap();
        assert!(compare(&expected).is_some());
    }

    #[test]
    fn only_what_differs_is_listed() {
        let list = |items: &[&str]| items.iter().map(ToString::to_string).collect::<Vec<_>>();
        let text = first_differences(&list(&["a", "b"]), &list(&["b", "c"]));
        assert_eq!(text, "-a\n+c");
    }
}
