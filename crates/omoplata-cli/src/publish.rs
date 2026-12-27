//! Changes as git pull request branches (ADR-0037): `omo git publish` and
//! `omo git pull`.
//!
//! `omo git bridge` writes everything that landed on a queue. That suits a
//! repository whose trunk is the authority. Where pull requests are merged in
//! git, git's main branch is the authority and omo's `trunk` only follows it, so
//! a change has to leave omo *before* it lands. [`cmd_publish`] writes the edits
//! of some changes, and nothing else, as one commit on a branch on top of the
//! git commit `trunk` came from.
//!
//! A branch can also move in git: a reviewer pushes a fix, or an earlier
//! container published it. Publishing replaces the branch's content, so it is
//! refused unless omo holds that content already ([`plan`]). [`cmd_pull`] is how
//! omo gets to hold it.
//!
//! What omo holds of a branch is the ref `git/published/<branch>`. It lives in
//! the op log, so an `omo op undo` that takes pulled edits out of a change also
//! takes back the claim that omo has them. The rules are proved in
//! `verus/omoplata_publish_model.rs` (O1-O7).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::Context;
use omoplata_git::{
    check_branch_writable, commit_tree, import_repo, resolve_git_dir, update_branch,
    write_git_commit, write_git_tree_from, GitImport, GitMap, GitObjectSource, GitOid, MapKind,
    ParentTree, WriteStats,
};
use omoplata_identity::{ChangeId, CommitId};
use omoplata_store::{ObjectId, Repository};
use omoplata_work::{
    flatten_values, OpLog, SavedGraph, StackEntry, StackVerb, TreeFile, WorkspaceRegistry,
};

use crate::changes::parse_id;
use crate::git_bridge::{load_map, signature, submission_titles, BridgeState};
use crate::stack::{
    conflicts_in, exit_code, finish, floor, order_by_stack, ready, require_not_folded, transact, Tx,
};
use crate::tree_merge::rebase_tree;
use crate::{exit, name_paths, oplog_path, resolve, resolve_workspace, short, stats};

const TRUNK: &str = omoplata_work::TRUNK;

/// A branch of the git repository, as last fetched.
struct Branch {
    /// `feature`, without `refs/heads/`.
    name: String,
    /// `refs/heads/feature`.
    full: String,
    /// Where the local branch is. Only this one is moved.
    local: Option<GitOid>,
    /// The newest commit known for it, here or on a remote.
    tip: Option<GitOid>,
}

impl Branch {
    /// Find `name` in `import`.
    ///
    /// Someone may have pushed to the branch, which `git fetch` shows on the
    /// remote-tracking ref only. So that counts too, as long as one of the refs
    /// contains all the others.
    fn find(import: &GitImport, name: &str) -> anyhow::Result<Self> {
        let name = name.strip_prefix("refs/heads/").unwrap_or(name);
        anyhow::ensure!(!name.is_empty(), "the branch needs a name");
        let full = format!("refs/heads/{name}");
        let at = |wanted: &dyn Fn(&str) -> bool| -> Vec<GitOid> {
            let refs = import.refs.iter().filter(|(n, _)| wanted(n));
            refs.filter_map(|(_, oid)| import.peel_to_commit(*oid))
                .collect()
        };
        let local = at(&|n| n == full).first().copied();
        let all = at(&|n| {
            let tracked = n.strip_prefix("refs/remotes/");
            n == full || tracked.and_then(|r| r.split_once('/')).map(|r| r.1) == Some(name)
        });
        let newest = all
            .iter()
            .find(|tip| all.iter().all(|other| import.is_ancestor(*other, **tip)));
        anyhow::ensure!(
            newest.is_some() || all.is_empty(),
            "the local branch {name} and the one on the remote have diverged; make them agree in \
             git first (`git fetch --prune` drops a remote branch that is gone)"
        );
        Ok(Self {
            name: name.to_owned(),
            local,
            tip: newest.copied(),
            full,
        })
    }

    /// The omo ref that says which content of this branch omo holds.
    fn held_ref(&self) -> String {
        format!("{}{}", omoplata_work::PUBLISHED_PREFIX, self.name)
    }
}

/// How to publish onto a branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Plan {
    /// Commit on top of main: the branch is new, or main has all of it.
    Start,
    /// Commit on top of the branch. With `merge_main`, the commit also has main
    /// as a parent, because the content is based on a newer main than the
    /// branch.
    Append { merge_main: bool },
    /// The branch has commits whose content omo does not hold.
    PullFirst,
}

/// What a branch looks like to [`plan`].
#[derive(Debug, Clone, Copy)]
struct Tip<'a> {
    /// The branch's content.
    tree: &'a str,
    /// Main contains the branch.
    in_main: bool,
    /// The branch contains main.
    has_main: bool,
}

/// Decide how to publish onto a branch at `tip`, `None` if there is none, when
/// omo holds the content `held` of it.
///
/// Comparing content and not commits is enough: the new commit replaces the
/// content only, and has the branch as its parent.
fn plan(tip: Option<Tip<'_>>, held: Option<&str>) -> Plan {
    match tip {
        None => Plan::Start,
        Some(tip) if tip.in_main => Plan::Start,
        Some(tip) if held == Some(tip.tree) => Plan::Append {
            merge_main: !tip.has_main,
        },
        Some(_) => Plan::PullFirst,
    }
}

/// The changes each branch was published from, in `.omoplata/git/published.json`.
///
/// A branch keeps all of them: publishing only some would take the others' edits
/// off it. The list only grows while the branch lives, so it does not matter
/// that `omo op undo` leaves it alone.
struct Published {
    path: PathBuf,
    branches: BTreeMap<String, Vec<ChangeId>>,
}

impl Published {
    fn load(repo: &Repository) -> anyhow::Result<Self> {
        let path = repo.control_dir().join("git").join("published.json");
        let branches = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("reading {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Self { path, branches })
    }

    /// The changes on `branch`, each replaced by the one it was folded into.
    fn on(&self, branch: &str, graph: &SavedGraph) -> Vec<ChangeId> {
        let mut out: Vec<ChangeId> = Vec::new();
        for change in self.branches.get(branch).into_iter().flatten() {
            let folded = |c: &ChangeId| Some(graph.get(c)?.folded_into.as_ref()?.change.clone());
            // A fold only goes to a change that is still there, so this ends.
            let now = std::iter::successors(Some(change.clone()), folded).last();
            out.extend(now.filter(|c| !out.contains(c)));
        }
        out
    }

    /// Record what `branch` is made of now. Call it with the repository locked: the
    /// file is read again, so that a publish of another branch is not lost.
    fn record(repo: &Repository, branch: &str, changes: Vec<ChangeId>) -> anyhow::Result<()> {
        let mut now = Self::load(repo)?;
        now.branches.insert(branch.to_owned(), changes);
        if let Some(dir) = now.path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let json = serde_json::to_string_pretty(&now.branches)?;
        omoplata_store::atomic_write(&now.path, json.as_bytes())?;
        Ok(())
    }
}

/// The git commit `trunk` last agreed with, which changes are published onto.
fn main_commit(repo: &Repository, import: &GitImport) -> anyhow::Result<(GitOid, ObjectId)> {
    let state = BridgeState::load(repo, TRUNK)?;
    let commit = state
        .commit_oid()?
        .context("trunk did not come from git; run `omo git import` first")?;
    let tree = import.omo_id_of_commit(commit).with_context(|| {
        format!(
            "git commit {}, which trunk is at, is not in this git repository; name the one trunk \
             was imported from",
            short(&commit.hex())
        )
    })?;
    Ok((commit, tree.clone()))
}

/// Read the git repository, and record its objects and nothing else.
fn read_git(repo: &Repository, git_dir: &Path) -> anyhow::Result<GitImport> {
    let import = import_repo(git_dir, repo)?;
    crate::check_import(repo, &import)?;
    let _guard = repo.lock()?;
    let path = GitMap::path_in(repo);
    let mut map = load_map(&path)?;
    map.record_import(&import)?;
    map.save(&path)?;
    Ok(import)
}

fn tree_of(import: &GitImport, commit: GitOid) -> anyhow::Result<ObjectId> {
    let tree = import.omo_id_of_commit(commit);
    tree.cloned()
        .with_context(|| format!("git commit {} was not imported", short(&commit.hex())))
}

/// The content of `branch` that omo holds in the changes it was published from,
/// if any.
///
/// A change whose workspace was made anew since does not hold it any more: it
/// has the name, and none of the edits.
fn held_content(log: &OpLog, branch: &Branch, from: &[ChangeId]) -> Option<CommitId> {
    let name = branch.held_ref();
    let tree = log.refs_now().get(&name)?.clone();
    let since = log.set_at(&name)?;
    let started_over = |c: &ChangeId| {
        let start = log.start_of(c.as_str());
        start.is_none_or(|(seq, _)| seq > since)
    };
    (!from.iter().any(started_over)).then_some(tree)
}

/// The edits of `changes`, in that order, on top of `main`. The error says, in
/// words, why there is no such tree.
fn apply(
    tx: &Tx<'_>,
    changes: &[ChangeId],
    main: &ObjectId,
) -> anyhow::Result<Result<ObjectId, String>> {
    let tree = match compose(tx, changes, main, &[])? {
        Ok(tree) => tree,
        Err(reason) => return Ok(Err(reason)),
    };
    let files = flatten_values(tx.repo, &tree)?;
    let conflicted = files.iter().filter(|(_, file)| file.kind.is_conflicted());
    let paths: Vec<String> = conflicted.map(|(path, _)| path.clone()).collect();
    if paths.is_empty() {
        return Ok(Ok(tree));
    }
    Ok(Err(format!(
        "the result has conflicts in {}",
        name_paths(&paths)
    )))
}

/// [`apply`], with conflicts in the tree if there are any. The changes in `now`
/// are taken from there, and the others from the op log.
fn compose(
    tx: &Tx<'_>,
    changes: &[ChangeId],
    main: &ObjectId,
    now: &[StackEntry],
) -> anyhow::Result<Result<ObjectId, String>> {
    let graph = tx.log.graph();
    let mut tree = main.clone();
    for change in changes {
        let stack = graph.stack_of(change);
        let entry = now
            .iter()
            .chain(&stack)
            .find(|e| e.change == *change)
            .with_context(|| format!("change {change} has no snapshot (see `omo log`)"))?;
        let base = match &entry.base {
            Some(base) => base.clone(),
            None => floor(tx, TRUNK, entry)?,
        };
        let (base, tip) = (parse_id(base.as_str())?, parse_id(entry.tip.as_str())?);
        tree = match rebase_tree(tx.repo, &base, &tree, &tip)? {
            Ok(tree) => tree,
            Err(reason) => return Ok(Err(format!("{change} does not apply: {reason}"))),
        };
    }
    Ok(Ok(tree))
}

/// The files in which `got` is not `want`. Two conflicts are taken as the same:
/// nothing is published until a person has settled them.
fn lost_in(repo: &Repository, want: &ObjectId, got: &ObjectId) -> anyhow::Result<Vec<String>> {
    let (want, got) = (flatten_values(repo, want)?, flatten_values(repo, got)?);
    let paths: BTreeSet<&String> = want.keys().chain(got.keys()).collect();
    let conflicted = |file: Option<&TreeFile>| file.is_some_and(|f| f.kind.is_conflicted());
    let differs = |path: &&String| {
        let (want, got) = (want.get(*path), got.get(*path));
        want != got && !(conflicted(want) && conflicted(got))
    };
    Ok(paths.into_iter().filter(differs).cloned().collect())
}

/// The commit message: `message`, or the titles the changes were submitted with.
fn commit_message(repo: &Repository, message: Option<String>, changes: &[ChangeId]) -> String {
    if let Some(message) = message {
        return message;
    }
    let (_, titles) = submission_titles(repo);
    let mut out: Vec<&str> = Vec::new();
    for change in changes {
        let title = titles.get(change.as_str()).map(String::as_str);
        let title = title.unwrap_or_else(|| change.as_str());
        if !out.contains(&title) {
            out.push(title);
        }
    }
    out.join("; ")
}

/// The commit author when the caller names none: the one git would use.
fn git_identity(git_dir: &Path) -> Option<String> {
    let get = |key: &str| {
        let mut git = std::process::Command::new("git");
        let out = git.arg("-C").arg(git_dir).args(["config", key]).output();
        let out = out.ok().filter(|out| out.status.success())?;
        let value = String::from_utf8(out.stdout).ok()?.trim().to_owned();
        (!value.is_empty()).then_some(value)
    };
    Some(format!("{} <{}>", get("user.name")?, get("user.email")?))
}

/// What to publish, and where.
pub(crate) struct Request {
    pub(crate) git_dir: PathBuf,
    pub(crate) branch: String,
    /// The changes; none means the one the workspace is on.
    pub(crate) changes: Vec<String>,
    pub(crate) workspace: Option<String>,
    pub(crate) message: Option<String>,
    pub(crate) author: Option<String>,
}

/// What a publish did.
enum Outcome {
    Committed { commit: GitOid, merged_main: bool },
    UpToDate(GitOid),
    Nothing,
    PullFirst(GitOid),
    Conflict(String),
}

/// `omo git publish <git-dir> --branch B [change]...`.
pub(crate) fn cmd_publish(repo: Option<PathBuf>, request: Request) -> anyhow::Result<i32> {
    let repo = Repository::open(resolve(repo)?)?;
    let git_dir = resolve_git_dir(&request.git_dir)?;
    let author = request.author.or_else(|| {
        let from_env = std::env::var_os("GIT_AUTHOR_NAME").is_some()
            && std::env::var_os("GIT_AUTHOR_EMAIL").is_some();
        (!from_env).then(|| git_identity(&git_dir)).flatten()
    });
    let author = signature(author.as_deref())?;

    let mut changes: Vec<ChangeId> = request.changes.into_iter().map(ChangeId::new).collect();
    if changes.is_empty() {
        let reg = WorkspaceRegistry::load(WorkspaceRegistry::path_in(&repo))?;
        let ws = resolve_workspace(&reg, request.workspace.as_deref())?;
        changes.push(ws.change.clone());
    }
    let import = read_git(&repo, &git_dir)?;
    let branch = Branch::find(&import, &request.branch)?;
    check_branch_writable(&git_dir, &branch.full)?;
    let (main, main_tree) = main_commit(&repo, &import)?;
    let tip = branch
        .tip
        .map(|t| Ok::<_, anyhow::Error>((t, tree_of(&import, t)?)));
    let tip = tip.transpose()?;
    let in_main = tip
        .as_ref()
        .is_some_and(|(t, _)| import.is_ancestor(*t, main));

    let published = Published::load(&repo)?;
    let mut on_branch = Vec::new();
    if tip.is_some() && !in_main {
        let graph = OpLog::load(oplog_path(&repo))?.graph();
        let mut all = published.on(&branch.name, &graph);
        on_branch.clone_from(&all);
        changes.retain(|c| !all.contains(c));
        all.append(&mut changes);
        changes = all;
    }
    crate::snapshot_workspaces_of(&repo, &changes)?;

    let outcome = transact(&repo, |tx| {
        let graph = tx.log.graph();
        require_not_folded(&graph, &changes)?;
        order_by_stack(&graph, &mut changes);
        let held = held_content(&tx.log, &branch, &on_branch);
        let tree_text = tip.as_ref().map(|(_, tree)| tree.to_string());
        let seen = tip
            .as_ref()
            .zip(tree_text.as_ref())
            .map(|((t, _), tree)| Tip {
                tree,
                in_main,
                has_main: import.is_ancestor(main, *t),
            });
        let plan = plan(seen, held.as_ref().map(CommitId::as_str));
        // The commits to build on, the first one's content being what changes.
        let parents: Vec<(GitOid, ObjectId)> = match (plan, &tip) {
            (Plan::PullFirst, Some((t, _))) => return Ok(Outcome::PullFirst(*t)),
            (Plan::Append { merge_main }, Some(tip)) => {
                let main = merge_main.then(|| (main, main_tree.clone()));
                std::iter::once(tip.clone()).chain(main).collect()
            }
            _ => vec![(main, main_tree.clone())],
        };
        let tree = match apply(tx, &changes, &main_tree)? {
            Ok(tree) => tree,
            Err(reason) => return Ok(Outcome::Conflict(reason)),
        };
        if parents.len() == 1 && parents[0].1 == tree {
            if !matches!(plan, Plan::Append { .. }) {
                return Ok(Outcome::Nothing);
            }
            let tip = parents[0].0;
            // A change that adds nothing yet still joins the branch, or its later
            // edits would be left out. Setting the ref again vouches for it too.
            if changes.iter().any(|c| !on_branch.contains(c)) {
                Published::record(&repo, &branch.name, changes.clone())?;
                let note = format!("git publish {} to {}", tip.hex(), branch.name);
                tx.log.set_ref(branch.held_ref(), held, Some(note));
            }
            // The tip may be known from the remote only.
            if branch.local != Some(tip) {
                update_branch(&git_dir, &branch.full, branch.local, tip)?;
            }
            return Ok(Outcome::UpToDate(tip));
        }

        let map_path = GitMap::path_in(&repo);
        let mut map = load_map(&map_path)?;
        let mut src = GitObjectSource::new(&git_dir);
        let mut parent_trees = Vec::new();
        for (commit, omo) in &parents {
            let git = commit_tree(&mut src, *commit)?;
            let git = git.with_context(|| format!("no git commit {}", commit.hex()))?;
            let omo = Some(omo.clone());
            parent_trees.push(ParentTree { git, omo });
        }
        let mut stats = WriteStats::default();
        let git_tree = write_git_tree_from(
            &repo,
            &tree,
            &parent_trees,
            None,
            &mut src,
            &mut map,
            &mut stats,
        )?;
        let message = commit_message(&repo, request.message, &changes);
        let oids: Vec<GitOid> = parents.iter().map(|(oid, _)| *oid).collect();
        let commit = write_git_commit(&mut src, git_tree, &oids, &author, &author, &message)?;
        // Read back from disk, before anything points at the commit.
        let mut written = GitObjectSource::new(&git_dir);
        let pair = [(commit, tree.clone())];
        stats::check_commits(&repo, "git publish", pair, |id| written.get(id))?;
        map.insert(commit, MapKind::Commit, tree.clone())?;
        map.save(&map_path)?;
        Published::record(&repo, &branch.name, changes.clone())?;
        // If the process dies after this, the op log does not say that omo holds
        // the branch, and the next publish asks for a pull. That is harmless.
        update_branch(&git_dir, &branch.full, branch.local, commit)?;
        let note = format!("git publish {} to {}", commit.hex(), branch.name);
        let tree = CommitId::new(tree.to_string());
        tx.log.set_ref(branch.held_ref(), Some(tree), Some(note));
        Ok(Outcome::Committed {
            commit,
            merged_main: oids.len() > 1,
        })
    })?;

    let name = &branch.name;
    let names: Vec<&str> = changes.iter().map(ChangeId::as_str).collect();
    Ok(match outcome {
        Outcome::Committed {
            commit,
            merged_main,
        } => {
            let with = if merged_main {
                ", with main merged"
            } else {
                ""
            };
            println!(
                "published [{}] to {name} at {}{with}",
                names.join(", "),
                short(&commit.hex())
            );
            println!("push it with `git push origin {name}`");
            exit::OK
        }
        Outcome::UpToDate(tip) => {
            println!("{name}: up to date at {}", short(&tip.hex()));
            exit::OK
        }
        Outcome::Nothing => {
            println!(
                "nothing to publish: [{}] adds nothing to main",
                names.join(", ")
            );
            exit::OK
        }
        Outcome::PullFirst(tip) => anyhow::bail!(
            "{name} is at {}, which has content that omo does not hold, and publishing would \
             take it off the branch. Run `omo git pull {} --branch {name}` first (nothing was \
             published)",
            short(&tip.hex()),
            request.git_dir.display()
        ),
        Outcome::Conflict(reason) => {
            eprintln!(
                "conflict: {reason}. Run `omo update`, resolve what it reports in the workspace, \
                 and publish again (nothing was published)"
            );
            1
        }
    })
}

/// `omo git pull <git-dir> --branch B [--workspace W]`: merge what others put on
/// a published branch into the workspace's change.
pub(crate) fn cmd_pull(
    repo: Option<PathBuf>,
    git_dir: &Path,
    branch: &str,
    workspace: Option<&str>,
) -> anyhow::Result<i32> {
    let repo = Repository::open(resolve(repo)?)?;
    let git_dir = resolve_git_dir(git_dir)?;
    let import = read_git(&repo, &git_dir)?;
    let branch = Branch::find(&import, branch)?;
    let name = &branch.name;
    let tip = branch
        .tip
        .with_context(|| format!("there is no branch {name} in {}", git_dir.display()))?;
    let (main, main_tree) = main_commit(&repo, &import)?;
    if import.is_ancestor(tip, main) {
        println!("nothing to pull: main has all of {name}");
        return Ok(exit::OK);
    }
    let theirs = tree_of(&import, tip)?;
    let theirs_id = CommitId::new(theirs.to_string());

    let published = Published::load(&repo)?;
    let pulled = transact(&repo, |tx| {
        let ready = ready(tx, workspace)?;
        let mut changes = published.on(name, &tx.log.graph());
        // A branch of the same name may have come and gone. What omo held of
        // that one says nothing about this one.
        let ours = import.ancestors_of(&[main]);
        let on_branch = |tree: &CommitId| {
            let mut commits = import.ancestors_of(&[tip]).into_iter();
            commits.any(|c| {
                let id = import.omo_id_of_commit(c).map(ToString::to_string);
                !ours.contains(&c) && id.as_deref() == Some(tree.as_str())
            })
        };
        let held = held_content(&tx.log, &branch, &changes).filter(on_branch);
        if held.as_ref() == Some(&theirs_id) {
            return Ok(None);
        }
        if held.is_none() {
            // All of the branch goes into this change, less what the changes
            // below it do already. So the branch is made of those too.
            let below = &ready.entries[..ready.at];
            changes = below.iter().map(|e| e.change.clone()).collect();
        }
        // What the branch adds: since omo last held it, or else since it left
        // main.
        let base = match held {
            Some(held) => parse_id(held.as_str())?,
            None => match import.merge_bases(&[main], tip).as_slice() {
                [base] => tree_of(&import, *base)?,
                bases => anyhow::bail!(
                    "{name} and main have {} best common ancestors, not one; merge main into \
                     {name} in git first (nothing was changed)",
                    bases.len()
                ),
            },
        };
        let entry = &ready.entries[ready.at];
        let (ws, change) = (ready.ws.name.clone(), entry.change.clone());
        let ours = parse_id(entry.tip.as_str())?;
        let merged = rebase_tree(&repo, &base, &theirs, &ours)?.map_err(|reason| {
            anyhow::anyhow!("cannot pull {name} into {change}: {reason} (nothing was changed)")
        })?;

        let mut after = ready.entries.clone();
        after[ready.at].tip = CommitId::new(merged.to_string());
        after[ready.at].source = None;
        let blocked = omoplata_work::stack::sync(&mut after, crate::stack::merge_in(&repo))?;
        if let Some(blocked) = blocked {
            anyhow::bail!(
                "cannot pull {name} into {change}, because {}, above it, does not apply on top: \
                 {} (nothing was changed)",
                blocked.change,
                blocked.reason
            );
        }
        if !changes.contains(&change) {
            changes.push(change.clone());
        }
        // From here on omo claims to hold all of the branch, so the changes must
        // publish what the branch and they add up to. They do not if someone
        // took back an edit that another change makes: this one never had it.
        order_by_stack(&tx.log.graph(), &mut changes);
        let before = apply(tx, &changes, &main_tree)?.map_err(|reason| {
            anyhow::anyhow!(
                "cannot pull {name} yet: {reason}. Run `omo update` and resolve what it reports \
                 first (nothing was changed)"
            )
        })?;
        let refuse = |reason: String| {
            anyhow::anyhow!(
                "cannot pull {name} into {change}: {reason}. `omo switch` to the change that \
                 has the edit, or to the topmost one on the branch, and pull there (nothing was \
                 changed)"
            )
        };
        let want = rebase_tree(&repo, &base, &theirs, &before)?;
        let want = want.map_err(|reason| refuse(reason.to_string()))?;
        let got = compose(tx, &changes, &main_tree, &after)?.map_err(refuse)?;
        let lost = lost_in(&repo, &want, &got)?;
        if !lost.is_empty() {
            return Err(refuse(format!(
                "publishing would then undo what the branch has in {}",
                name_paths(&lost)
            )));
        }
        Published::record(&repo, name, changes)?;
        let verb = StackVerb::Amend {
            change: change.clone(),
        };
        let carried = finish(tx, ready, verb, change.clone(), after)?;
        // In the same undo step as the edits it vouches for.
        let note = format!("git pull {} from {name}", tip.hex());
        tx.log
            .set_ref(branch.held_ref(), Some(theirs_id.clone()), Some(note));
        Ok(Some((change, ws, carried)))
    })?;

    let Some((change, ws, carried)) = pulled else {
        println!("nothing to pull: omo holds {name} at {}", short(&tip.hex()));
        return Ok(exit::OK);
    };
    println!(
        "pulled {name} at {} into {change} (workspace {ws})",
        short(&tip.hex())
    );
    if carried {
        // `finish` named the changes above that conflict now.
        let log = OpLog::load(oplog_path(&repo))?;
        if let Some(tip) = log.refs_now().get(change.as_str()) {
            let count = conflicts_in(&repo, tip)?;
            if count > 0 {
                eprintln!("{change} now carries {count} conflict value(s)");
            }
        }
        eprintln!("resolve the conflicts in workspace {ws}, or go back with `omo op undo`");
    }
    Ok(exit_code(carried))
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn tip(tree: &str, in_main: bool, has_main: bool) -> Option<Tip<'_>> {
        Some(Tip {
            tree,
            in_main,
            has_main,
        })
    }

    #[test]
    fn a_branch_is_only_replaced_if_omo_holds_its_content() {
        // (branch, held) -> plan
        let append = |merge_main| Plan::Append { merge_main };
        assert_eq!(plan(None, None), Plan::Start);
        // A deleted branch starts over.
        assert_eq!(plan(None, Some("t")), Plan::Start);
        assert_eq!(plan(tip("t", true, false), None), Plan::Start);
        assert_eq!(plan(tip("t", true, true), Some("u")), Plan::Start);
        assert_eq!(plan(tip("t", false, true), Some("t")), append(false));
        assert_eq!(plan(tip("t", false, false), Some("t")), append(true));
        assert_eq!(plan(tip("t", false, true), None), Plan::PullFirst);
        assert_eq!(plan(tip("t", false, true), Some("u")), Plan::PullFirst);
    }
}
