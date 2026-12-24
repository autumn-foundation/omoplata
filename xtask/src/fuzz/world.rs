//! One run of a case: a real `omo` repository, and the model it must agree with.
//!
//! After every step the world checks what a user would lose if `omo` were wrong:
//! the landed files, each agent's working copy and each change's recorded tree.

use std::cell::{Cell, RefCell};
use std::fs::File as OsFile;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use smop::prelude::*;

use super::case::{Step, Verb, AGENTS, FILES, SLOTS, VALUES};
use super::model::{self, Body, File, Merged, Take, Text, Tree};
use crate::git::{Git, START};

/// No command on a repository this small takes longer, unless it hangs.
const PATIENCE: Duration = Duration::from_secs(60);
const IGNORED: &str = "build/\n*.log\n";

/// A broken promise. `kind` is the same for every case that breaks it the same
/// way, so it names the finding; `detail` is about this case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Broken {
    pub kind: String,
    pub detail: String,
}

/// Why a case stopped early.
#[derive(Debug)]
pub enum Stop {
    /// `omo` is wrong.
    Broken(Broken),
    /// The harness could not do its own part, such as writing a file.
    Harness(anyhow::Error),
}

impl From<anyhow::Error> for Stop {
    fn from(err: anyhow::Error) -> Self {
        Self::Harness(err)
    }
}

type Outcome<T = ()> = std::result::Result<T, Stop>;

fn broken<T>(kind: impl Into<String>, detail: impl Into<String>) -> Outcome<T> {
    Err(Stop::Broken(Broken {
        kind: kind.into(),
        detail: detail.into(),
    }))
}

/// Whether a step did something, or made no sense where it stood.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Did {
    Ran,
    Skipped,
}

/// A change of a stack.
#[derive(Debug, Clone)]
struct Change {
    name: String,
    /// The edit its author made, as the trees before and after it.
    edit: (Tree, Tree),
    /// Its files now, on top of the changes below.
    tree: Tree,
    /// Its files when it last landed.
    landed: Option<Tree>,
}

/// An agent's workspace. Between steps it is on the top change of its stack.
#[derive(Debug, Clone)]
struct Agent {
    name: String,
    dir: PathBuf,
    /// What `dir` must hold: what was checked out there, and the edits since.
    files: Tree,
    /// The trunk the stack was started from.
    start: Tree,
    stack: Vec<Change>,
    /// How many changes, from the bottom, have landed.
    landed: usize,
    /// How many, from the bottom, the stack commands must leave alone: the
    /// landed ones, and a first change whose name landed in an earlier workspace.
    fixed: usize,
    /// What the next landing is an edit of: the last landed tree, or `start`.
    base: Tree,
}

impl Agent {
    fn top(&self) -> Outcome<&Change> {
        self.stack
            .last()
            .context("an agent has no change")
            .map_err(Stop::Harness)
    }

    /// The tree change `at` sits on.
    fn below(&self, at: usize) -> &Tree {
        at.checked_sub(1)
            .and_then(|under| self.stack.get(under))
            .map_or(&self.start, |change| &change.tree)
    }

    /// Record `tree` as what the author made of change `at`.
    fn author(&mut self, at: usize, tree: Tree) {
        let below = self.below(at).clone();
        if let Some(change) = self.stack.get_mut(at) {
            if change.tree != tree {
                change.edit = (below, tree.clone());
                change.tree = tree;
            }
        }
    }
}

/// Everything the model knows, so that an undo can go back to it.
#[derive(Debug, Clone)]
struct State {
    trunk: Tree,
    agents: Vec<Agent>,
}

/// A moment an undo can return to.
struct Checkpoint {
    /// The newest operation at that moment.
    seq: u64,
    refs: String,
    state: State,
}

struct Ran {
    code: i32,
    stdout: String,
    stderr: String,
}

pub struct World {
    dir: PathBuf,
    omo: PathBuf,
    git: Git,
    state: State,
    checkpoints: Vec<Checkpoint>,
    /// Numbers for names that must be new.
    names: Cell<usize>,
    /// The commands so far, as a shell script to read.
    transcript: RefCell<String>,
}

impl World {
    /// A repository imported from git, with one workspace per agent.
    pub fn new(dir: &Path, omo: &Path) -> Outcome<Self> {
        let mut trunk = Tree::new();
        for (value, path) in [(9, 0), (10, 1), (11, 2), (12, 3)] {
            let path = FILES[path];
            let rust = model::is_rust(path);
            let text = Text::new(rust, value).render(rust);
            trunk.insert(path.into(), File::bytes(text));
        }
        trunk.insert(".gitignore".into(), File::bytes(IGNORED.into()));

        let git = Git::init(dir.join("git"))?;
        let mut world = Self {
            dir: dir.to_path_buf(),
            omo: omo.to_path_buf(),
            git,
            state: State {
                trunk,
                agents: Vec::new(),
            },
            checkpoints: Vec::new(),
            names: Cell::new(0),
            transcript: RefCell::new(String::new()),
        };
        world.commit_trunk(None)?;
        world.ok(&["init", "."])?;
        world.ok(&["git", "import", "git"])?;
        for at in 0..AGENTS {
            let agent = world.start_agent(&format!("agent{at}"))?;
            world.state.agents.push(agent);
        }
        world.verify()?;
        world.checkpoint()?;
        Ok(world)
    }

    pub fn transcript(&self) -> String {
        self.transcript.borrow().clone()
    }

    pub fn step(&mut self, step: &Step) -> Outcome<Did> {
        self.note(&format!("# {step}"));
        let agent = step.arg(0, AGENTS);
        match step.verb {
            Verb::Slot
            | Verb::Create
            | Verb::Binary
            | Verb::Link
            | Verb::Exec
            | Verb::Newline
            | Verb::Delete => self.edit(agent, step.verb, step, 1),
            Verb::Ignored => {
                let path = self.state.agents[agent].dir.join("build/out.log");
                fs::write_with_parents(path, format!("{}\n", step.arg(1, VALUES)))?;
                Ok(Did::Ran)
            }
            Verb::Snapshot => {
                self.snapshot(agent)?;
                self.verify_agent(agent)?;
                self.checkpoint()?;
                Ok(Did::Ran)
            }
            Verb::New => self.new_change(agent),
            Verb::Amend => self.amend(agent, step),
            Verb::Reorder => self.reorder(agent, step),
            Verb::Split => self.split(agent, FILES[step.arg(1, FILES.len())]),
            Verb::Fold => self.fold(agent),
            Verb::Absorb => self.absorb(agent, step.arg(1, 2) == 1),
            Verb::Land => self.land(agent, step),
            Verb::Race => self.race(),
            Verb::Undo => self.undo(step.arg(0, self.checkpoints.len())),
            Verb::Refresh => self.refresh(agent),
            Verb::Repack => {
                let loose: &[&str] = if step.arg(0, 2) == 1 {
                    &["repack", "--loose"]
                } else {
                    &["repack"]
                };
                self.maintain(loose)
            }
            Verb::Gc => self.maintain(&["gc", "--grace", "0"]),
            Verb::Expire => {
                self.checkpoints.clear();
                let keep = step.arg(0, 20).to_string();
                self.maintain(&["op", "expire", "--keep", &keep])
            }
            Verb::Bridge => {
                self.bridge()?;
                Ok(Did::Ran)
            }
            Verb::GitEdit => self.git_edit(step),
            Verb::Kill => self.kill(agent, step),
        }
    }

    /// The last checks of a case: nothing is lost by packing and collecting
    /// everything, and git accepts the result.
    pub fn finish(&mut self) -> Outcome {
        self.note("# finish");
        for agent in 0..AGENTS {
            self.snapshot(agent)?;
        }
        self.maintain(&["repack"])?;
        self.maintain(&["gc", "--grace", "0"])?;
        self.bridge()?;
        let fsck = ["fsck", "--strict", "--no-dangling"];
        if let Err(err) = self.git.run(&fsck) {
            return broken(
                "git fsck rejects the bridged repository",
                format!("{err:#}"),
            );
        }
        Ok(())
    }

    // --- steps -----------------------------------------------------------

    /// Edit the file named by argument `first` of `step` in the working copy.
    fn edit(&mut self, agent: usize, verb: Verb, step: &Step, first: usize) -> Outcome<Did> {
        let agent = &mut self.state.agents[agent];
        let mut files = agent.files.clone();
        let path = FILES[step.arg(first, FILES.len())];
        match edited(&files, path, verb, step, first) {
            None => return Ok(Did::Skipped),
            Some(Edit::Delete) => files.remove(path),
            Some(Edit::Write(file)) => files.insert(path.into(), file),
        };
        if model::has_file_as_directory(&files) {
            return Ok(Did::Skipped);
        }
        model::write(&agent.dir, path, files.get(path))?;
        agent.files = files;
        Ok(Did::Ran)
    }

    /// Record the working copy into the top change.
    fn snapshot(&mut self, agent: usize) -> Outcome {
        self.expect_working_copy(agent)?;
        self.on(agent, &["stack"])?;
        self.expect_working_copy(agent)?;
        let tree = self.state.agents[agent].files.clone();
        let agent = &mut self.state.agents[agent];
        let top = agent.stack.len() - 1;
        agent.author(top, tree);
        Ok(())
    }

    /// Record every working copy, so that [`take_back`](Self::take_back) can
    /// return to this moment.
    fn prepare(&mut self) -> Outcome {
        (0..AGENTS).try_for_each(|agent| self.snapshot(agent))?;
        self.checkpoint()
    }

    /// Undo what was done since [`prepare`](Self::prepare).
    fn take_back(&mut self) -> Outcome<Did> {
        self.undo(self.checkpoints.len().saturating_sub(1))
    }

    fn new_change(&mut self, agent: usize) -> Outcome<Did> {
        self.snapshot(agent)?;
        let name = self.fresh("change");
        self.on(agent, &["new", &name])?;
        let agent = &mut self.state.agents[agent];
        let tree = agent.top()?.tree.clone();
        agent.stack.push(Change {
            name,
            edit: (tree.clone(), tree.clone()),
            tree,
            landed: None,
        });
        self.recorded()
    }

    /// Edit a change below the top, and go back up.
    fn amend(&mut self, agent: usize, step: &Step) -> Outcome<Did> {
        let top = self.state.agents[agent].stack.len() - 1;
        if top == 0 {
            return Ok(Did::Skipped);
        }
        let at = top - 1 - step.arg(1, top);
        self.prepare()?;
        let lower = self.state.agents[agent].stack[at].clone();
        let upper = self.state.agents[agent].stack[top].name.clone();
        self.on(agent, &["switch", &lower.name])?;
        self.state.agents[agent].files = lower.tree;
        self.expect_working_copy(agent)?;
        self.edit(agent, Verb::Slot, step, 2)?;
        let tree = self.state.agents[agent].files.clone();
        self.on(agent, &["stack"])?;
        self.on(agent, &["switch", &upper])?;

        let clean = {
            let agent = &mut self.state.agents[agent];
            agent.author(at, tree);
            replay(agent, at + 1)
        };
        if !clean {
            return self.take_back();
        }
        let agent = &mut self.state.agents[agent];
        agent.files = agent.top()?.tree.clone();
        self.recorded()
    }

    fn reorder(&mut self, agent: usize, step: &Step) -> Outcome<Did> {
        let a = &self.state.agents[agent];
        let top = a.stack.len() - 1;
        let at = step.arg(1, top);
        if top == 0 || at < a.fixed {
            return Ok(Did::Skipped);
        }
        self.prepare()?;
        let name = self.state.agents[agent].name.clone();
        let at_index = at.to_string();
        let ran = self.omo(&["reorder", &at_index, "--workspace", &name])?;
        let a = &mut self.state.agents[agent];
        let below = a.below(at).clone();
        let (from, to) = &a.stack[at + 1].edit;
        let tree = match (model::merge(from, &below, to, Take::Onto), ran.code) {
            (Merged::Clean(tree), 0) => tree,
            (Merged::Clean(_), _) => return broken("a clean reorder failed", ran.stderr),
            (_, 0) => return broken("a reorder with a conflict was reported clean", ran.stdout),
            (_, 3) => return self.take_back(),
            _ => return self.recorded(),
        };
        let whole = a.stack[at + 1].tree.clone();
        a.stack.swap(at, at + 1);
        a.stack[at].tree = tree.clone();
        a.stack[at + 1].edit = (tree, whole.clone());
        a.stack[at + 1].tree = whole;
        // The workspace stays on its change, which may not be the top one now.
        let name = self.state.agents[agent].top()?.name.clone();
        self.on(agent, &["switch", &name])?;
        self.recorded()
    }

    fn split(&mut self, agent: usize, path: &str) -> Outcome<Did> {
        self.snapshot(agent)?;
        let a = &self.state.agents[agent];
        let top = a.stack.len() - 1;
        let (below, tree) = (a.below(top).clone(), a.stack[top].tree.clone());
        let inside = format!("{path}/");
        let stays = |p: &String| p == path || p.starts_with(&inside);
        let mut lower: Tree = below.clone();
        lower.retain(|p, _| !stays(p));
        lower.extend(tree.iter().filter(|(p, _)| stays(p)).map(own));
        if top < a.fixed || lower == below || lower == tree || model::has_file_as_directory(&lower)
        {
            return Ok(Did::Skipped);
        }
        let name = self.fresh("rest");
        self.on(agent, &["split", path, "--name", &name])?;
        let a = &mut self.state.agents[agent];
        a.stack[top].edit = (below, lower.clone());
        a.stack[top].tree = lower.clone();
        a.stack.push(Change {
            name,
            edit: (lower, tree.clone()),
            tree,
            landed: None,
        });
        self.recorded()
    }

    fn fold(&mut self, agent: usize) -> Outcome<Did> {
        let a = &self.state.agents[agent];
        let top = a.stack.len() - 1;
        if top <= a.fixed {
            return Ok(Did::Skipped);
        }
        self.snapshot(agent)?;
        self.on(agent, &["fold"])?;
        let a = &mut self.state.agents[agent];
        if let Some(folded) = a.stack.pop() {
            a.stack[top - 1].edit = (a.below(top - 1).clone(), folded.tree.clone());
            a.stack[top - 1].tree = folded.tree;
        }
        self.recorded()
    }

    /// Which change an edit belongs to is `omo`'s to decide, so the model learns
    /// the changes below the top from the result. The top must not change.
    fn absorb(&mut self, agent: usize, all: bool) -> Outcome<Did> {
        let a = &self.state.agents[agent];
        let top = a.stack.len() - 1;
        if top <= a.fixed {
            return Ok(Did::Skipped);
        }
        let tree = a.files.clone();
        let mut args = vec!["absorb", "--workspace", &a.name];
        args.extend(all.then_some("--all"));
        let ran = self.omo(&args)?;
        // Not an error: there may be nothing to absorb.
        if ran.code == 2 && !ran.stderr.contains("nothing was moved") {
            return broken("omo absorb failed", ran.stderr);
        }
        self.expect_working_copy(agent)?;
        self.snapshot(agent)?;
        for at in 0..top {
            let name = self.state.agents[agent].stack[at].name.clone();
            let tree = self.checkout(&name)?;
            let a = &mut self.state.agents[agent];
            if at < a.fixed && tree != a.stack[at].tree {
                return broken(
                    "absorb changed a landed change",
                    model::difference(&a.stack[at].tree, &tree).unwrap_or_default(),
                );
            }
            a.author(at, tree);
        }
        let a = &mut self.state.agents[agent];
        a.stack[top].edit = (a.below(top).clone(), tree);
        self.recorded()
    }

    /// Submit the stack up to a change, and return the submission.
    fn submit(&self, agent: usize, upto: usize) -> Outcome<String> {
        let id = self.fresh("s");
        let mut args = vec!["submit", &id, "--title", &id];
        let changes = &self.state.agents[agent].stack[..=upto];
        args.extend(changes.iter().map(|c| c.name.as_str()));
        self.ok(&args)?;
        Ok(id)
    }

    /// The change to land up to: never less than what has landed already.
    fn upto(&self, agent: usize, step: &Step) -> usize {
        let a = &self.state.agents[agent];
        step.arg(1, a.stack.len()).max(a.landed.saturating_sub(1))
    }

    /// What trunk must become if `agent` lands up to change `upto`.
    fn landing(&self, onto: &Tree, agent: usize, upto: usize, take: Take) -> Merged {
        let a = &self.state.agents[agent];
        model::merge(&a.base, onto, &a.stack[upto].tree, take)
    }

    /// Whether every change up to `upto` also lands cleanly by itself, one after
    /// the other. `omo` lands them that way (ADR-0035). If a change conflicts and
    /// one above it takes the edit back, the stack as a whole is clean, but `omo`
    /// may still carry the conflict or refuse.
    fn lands_in_steps(&self, onto: &Tree, agent: usize, upto: usize) -> bool {
        let a = &self.state.agents[agent];
        let mut trunk = onto.clone();
        a.stack[..=upto].iter().enumerate().all(|(at, change)| {
            let base = change.landed.as_ref().unwrap_or_else(|| a.below(at));
            match model::merge(base, &trunk, &change.tree, Take::Onto) {
                Merged::Clean(tree) => {
                    trunk = tree;
                    true
                }
                _ => false,
            }
        })
    }

    fn landed(&mut self, agent: usize, upto: usize, trunk: Tree) {
        let a = &mut self.state.agents[agent];
        a.base = a.stack[upto].tree.clone();
        for change in &mut a.stack[..=upto] {
            change.landed = Some(change.tree.clone());
        }
        a.landed = a.landed.max(upto + 1);
        a.fixed = a.fixed.max(a.landed);
        self.state.trunk = trunk;
    }

    fn land(&mut self, agent: usize, step: &Step) -> Outcome<Did> {
        self.prepare()?;
        let upto = self.upto(agent, step);
        let take = if step.arg(2, 3) == 1 {
            Take::Mine
        } else {
            Take::Onto
        };
        let expected = self.landing(&self.state.trunk, agent, upto, take);
        // Several changes can each have a say in what a conflict value holds.
        let one_step = upto == 0;
        let in_steps = self.lands_in_steps(&self.state.trunk, agent, upto);
        let id = self.submit(agent, upto)?;
        let ran = self.omo(&["land", &id])?;
        // A landing that carries conflict values still exits 0 (ADR-0011).
        let code = match ran.code {
            0 => self.omo(&["conflicts", "--queue", "trunk"])?.code,
            code => code,
        };
        match (expected, code) {
            (Merged::Clean(trunk), 0) => {
                self.landed(agent, upto, trunk);
                self.recorded()
            }
            (Merged::Clean(_), 3) if in_steps => {
                broken("a landing reports a false conflict", ran.stderr)
            }
            (Merged::Clean(_), code) if in_steps || code != 2 && code != 3 => {
                broken("a landing without conflicts failed", ran.stderr)
            }
            (_, 0) => broken("a landing with a conflict was reported clean", ran.stdout),
            (Merged::Values(trunk), 3) if one_step && step.arg(2, 3) != 0 => {
                self.resolve(take)?;
                self.landed(agent, upto, trunk);
                self.recorded()
            }
            (Merged::Values(_), 2) if one_step => {
                broken("a landing with a conflict value was refused", ran.stderr)
            }
            // Take the conflict back.
            (_, 3) => self.take_back(),
            // Refused: nothing may have moved.
            _ => self.recorded(),
        }
    }

    /// Take one side of every conflict value on trunk.
    fn resolve(&self, take: Take) -> Outcome {
        let side = match take {
            Take::Onto => "onto",
            Take::Mine => "mine",
        };
        for path in FILES {
            for _ in 0..=SLOTS {
                let ran = self.omo(&["conflicts", path, "--queue", "trunk"])?;
                if ran.code != 3 {
                    break;
                }
                let args = [
                    "resolve",
                    "apply",
                    path,
                    "--index",
                    "0",
                    "--take",
                    side,
                    "--allow-delete",
                ];
                let ran = self.omo(&args)?;
                if ran.code != 0 && ran.code != 3 {
                    return broken("a conflict value cannot be resolved", ran.stderr);
                }
            }
        }
        let ran = self.omo(&["conflicts", "--queue", "trunk"])?;
        if ran.code != 0 {
            return broken("conflict values are left after resolving all", ran.stdout);
        }
        Ok(())
    }

    /// Both agents land at the same moment. The order is open, so this only runs
    /// when either order gives the same tree.
    fn race(&mut self) -> Outcome<Did> {
        self.snapshot(0)?;
        self.snapshot(1)?;
        let upto = [0, 1].map(|agent| self.state.agents[agent].stack.len() - 1);
        let in_order = |first: usize, second: usize| {
            let trunk = &self.state.trunk;
            if !self.lands_in_steps(trunk, first, upto[first]) {
                return None;
            }
            let Merged::Clean(tree) = self.landing(trunk, first, upto[first], Take::Onto) else {
                return None;
            };
            match self.landing(&tree, second, upto[second], Take::Onto) {
                Merged::Clean(merged) if self.lands_in_steps(&tree, second, upto[second]) => {
                    Some(merged)
                }
                _ => None,
            }
        };
        let trunk = match (in_order(0, 1), in_order(1, 0)) {
            (Some(a), Some(b)) if a == b => a,
            _ => return self.recorded(),
        };
        let ids = [self.submit(0, upto[0])?, self.submit(1, upto[1])?];
        self.note(&format!("omo land {} & omo land {} & wait", ids[0], ids[1]));
        let children = [
            self.spawn(&["land", &ids[0]], "race0")?,
            self.spawn(&["land", &ids[1]], "race1")?,
        ];
        for (child, log) in children.into_iter().zip(["race0", "race1"]) {
            let ran = self.collect(child, log)?;
            if ran.code != 0 {
                return broken("a landing failed while another ran", ran.stderr);
            }
        }
        self.landed(0, upto[0], trunk.clone());
        self.landed(1, upto[1], trunk);
        self.recorded()
    }

    /// Go back to a checkpoint. Edits not in a snapshot are recorded first, so
    /// that the files after it are exactly those of the checkpoint.
    fn undo(&mut self, at: usize) -> Outcome<Did> {
        if at >= self.checkpoints.len() {
            return Ok(Did::Skipped);
        }
        for agent in 0..AGENTS {
            self.on(agent, &["stack"])?;
        }
        let seq = self.checkpoints[at].seq.to_string();
        self.ok(&["op", "undo", "--to", &seq])?;
        self.state = self.checkpoints[at].state.clone();
        // A plain `omo switch` is not an operation, so an undo does not take it
        // back. Go to the top change, where the model has every agent.
        for agent in 0..AGENTS {
            let name = self.state.agents[agent].top()?.name.clone();
            self.on(agent, &["switch", &name])?;
        }
        let refs = self.refs()?;
        if refs != self.checkpoints[at].refs {
            return broken(
                "an undo did not restore the refs",
                format!("expected\n{}\nactual\n{refs}", self.checkpoints[at].refs),
            );
        }
        self.recorded()
    }

    /// Throw the workspace away and start again from trunk under its name.
    fn refresh(&mut self, agent: usize) -> Outcome<Did> {
        let name = self.state.agents[agent].name.clone();
        self.ok(&["workspace", "remove", &name])?;
        let fixed = self.state.agents[agent].fixed.min(1);
        self.state.agents[agent] = Agent {
            fixed,
            ..self.start_agent(&name)?
        };
        // An undo cannot bring the removed directory back.
        self.checkpoints.clear();
        self.recorded()
    }

    fn maintain(&self, args: &[&str]) -> Outcome<Did> {
        self.ok(args)?;
        self.verify()?;
        Ok(Did::Ran)
    }

    /// Bridge trunk to git, and have git compare it with the model.
    fn bridge(&self) -> Outcome {
        self.ok(&["git", "bridge", "git"])?;
        let expected = self.dir.join(self.fresh("expected"));
        model::write_all(&expected, &self.state.trunk)?;
        let same = self
            .git
            .expect_same("the bridged trunk", "refs/heads/omo/trunk", &expected);
        fs::remove(&expected)?;
        same.or_else(|err| broken("the bridged trunk differs from trunk", format!("{err:#}")))
    }

    /// Someone who only uses git commits on top of the bridged trunk.
    fn git_edit(&mut self, step: &Step) -> Outcome<Did> {
        self.bridge()?;
        let path = FILES[step.arg(0, FILES.len())];
        let Some(Edit::Write(file)) = edited(&self.state.trunk, path, Verb::Slot, step, 0) else {
            return Ok(Did::Skipped);
        };
        self.state.trunk.insert(path.into(), file);
        self.commit_trunk(Some("refs/heads/omo/trunk"))?;
        self.ok(&["git", "import", "git", "--trunk", START])?;
        self.checkpoints.clear();
        self.recorded()
    }

    /// Kill a command part way. What it was doing must be done or not begun, and
    /// running it again must work.
    fn kill(&mut self, agent: usize, step: &Step) -> Outcome<Did> {
        let after = Duration::from_micros(step.arg(2, 6000) as u64);
        let name = self.state.agents[agent].name.clone();
        match step.arg(1, 4) {
            0 => {
                self.snapshot(agent)?;
                let upto = self.state.agents[agent].stack.len() - 1;
                let landing = self.landing(&self.state.trunk, agent, upto, Take::Onto);
                let in_steps = self.lands_in_steps(&self.state.trunk, agent, upto);
                let (Merged::Clean(trunk), true) = (landing, in_steps) else {
                    return self.recorded();
                };
                let id = self.submit(agent, upto)?;
                self.kill_after(&["land", &id], after)?;
                let actual = self.checkout("trunk")?;
                if actual != trunk {
                    self.expect_trunk(&actual, "a killed landing left trunk half done")?;
                    self.ok(&["land", &id])?;
                }
                self.landed(agent, upto, trunk);
            }
            1 => {
                self.kill_after(&["stack", "--workspace", &name], after)?;
                self.snapshot(agent)?;
            }
            2 => {
                self.kill_after(&["repack"], after)?;
                self.verify()?;
                self.ok(&["repack"])?;
            }
            _ => {
                self.kill_after(&["gc", "--grace", "0"], after)?;
                self.verify()?;
                self.ok(&["gc", "--grace", "0"])?;
            }
        }
        self.recorded()
    }

    // --- checks ----------------------------------------------------------

    /// A step that recorded operations is over: check everything, and let a
    /// later undo come back here.
    fn recorded(&mut self) -> Outcome<Did> {
        self.verify()?;
        self.checkpoint()?;
        Ok(Did::Ran)
    }

    fn verify(&self) -> Outcome {
        let trunk = self.checkout("trunk")?;
        self.expect_trunk(&trunk, "trunk has the wrong files")?;
        (0..AGENTS).try_for_each(|agent| self.verify_agent(agent))
    }

    fn expect_trunk(&self, actual: &Tree, kind: &str) -> Outcome {
        model::difference(&self.state.trunk, actual).map_or(Ok(()), |diff| broken(kind, diff))
    }

    /// The agent's working copy and every change of its stack hold the files the
    /// model expects.
    fn verify_agent(&self, agent: usize) -> Outcome {
        self.expect_working_copy(agent)?;
        for change in &self.state.agents[agent].stack {
            let tree = self.checkout(&change.name)?;
            if let Some(diff) = model::difference(&change.tree, &tree) {
                return broken(
                    "a change has the wrong files",
                    format!("{}: {diff}", change.name),
                );
            }
        }
        Ok(())
    }

    /// Nothing but its agent, a switch or an undo changes a working copy.
    fn expect_working_copy(&self, agent: usize) -> Outcome {
        let agent = &self.state.agents[agent];
        let actual = model::read(&agent.dir)?;
        model::difference(&agent.files, &actual).map_or(Ok(()), |diff| {
            broken("a working copy has the wrong files", diff)
        })
    }

    /// Remember this moment, if every working copy is recorded. Undo merges
    /// unrecorded edits, which the model does not follow.
    fn checkpoint(&mut self) -> Outcome {
        for agent in &self.state.agents {
            if agent.files != agent.top()?.tree {
                return Ok(());
            }
        }
        let log = self.ok(&["op", "log"])?;
        let seq = log
            .strip_prefix('#')
            .and_then(|rest| rest.split_once(' ')?.0.parse().ok())
            .with_context(|| format!("no operation number in {log:?}"))?;
        self.checkpoints.push(Checkpoint {
            seq,
            refs: self.refs()?,
            state: self.state.clone(),
        });
        Ok(())
    }

    /// The refs, less those of the workspaces [`checkout`](Self::checkout) adds.
    fn refs(&self) -> Outcome<String> {
        let refs = self.ok(&["ref", "list"])?;
        let kept = refs.lines().filter(|line| !line.starts_with("ws/probe"));
        Ok(kept.flat_map(|line| [line, "\n"]).collect())
    }

    /// The files a new workspace started from `from` gets.
    fn checkout(&self, from: &str) -> Outcome<Tree> {
        let name = self.fresh("probe");
        self.ok(&["workspace", "add", &name, &name, "--from", from])?;
        let tree = model::read(&self.dir.join(&name))?;
        self.ok(&["workspace", "remove", &name])?;
        fs::remove(self.dir.join(&name))?;
        Ok(tree)
    }

    // --- plumbing --------------------------------------------------------

    fn start_agent(&self, name: &str) -> Outcome<Agent> {
        let dir = self.fresh(name);
        self.ok(&["workspace", "add", name, &dir, "--from", "trunk"])?;
        let trunk = self.state.trunk.clone();
        Ok(Agent {
            name: name.into(),
            dir: self.dir.join(dir),
            files: trunk.clone(),
            start: trunk.clone(),
            stack: vec![Change {
                name: format!("ws/{name}"),
                edit: (trunk.clone(), trunk.clone()),
                tree: trunk.clone(),
                landed: None,
            }],
            landed: 0,
            fixed: 0,
            base: trunk,
        })
    }

    /// Commit the model's trunk to the git branch [`START`].
    fn commit_trunk(&self, parent: Option<&str>) -> Outcome {
        let files = self.dir.join(self.fresh("commit"));
        model::write_all(&files, &self.state.trunk)?;
        let tree = self.git.tree_of(&files)?;
        fs::remove(&files)?;
        let mut args = vec!["commit-tree", &tree, "-m", "From git"];
        if let Some(parent) = parent {
            args.extend(["-p", parent]);
        }
        let commit = self.git.cmd(&args).output()?;
        Ok(self.git.run(&["update-ref", START, commit.trim()])?)
    }

    fn fresh(&self, what: &str) -> String {
        self.names.set(self.names.get() + 1);
        format!("{what}-{}", self.names.get())
    }

    fn note(&self, line: &str) {
        let mut transcript = self.transcript.borrow_mut();
        transcript.push_str(line);
        transcript.push('\n');
    }

    /// Run a command on an agent's workspace that must succeed.
    fn on(&self, agent: usize, args: &[&str]) -> Outcome<String> {
        let name = &self.state.agents[agent].name;
        self.ok(&[args, &["--workspace", name]].concat())
    }

    /// Run a command that must succeed. Carried conflict values (3) are fine:
    /// whoever expects none checks the files.
    fn ok(&self, args: &[&str]) -> Outcome<String> {
        let ran = self.omo(args)?;
        if ran.code != 0 && ran.code != 3 {
            let verb = args.first().copied().unwrap_or_default();
            return broken(
                format!("omo {verb} failed"),
                format!("omo {}\n{}", args.join(" "), ran.stderr),
            );
        }
        Ok(ran.stdout)
    }

    fn omo(&self, args: &[&str]) -> Outcome<Ran> {
        let ran = self.collect(self.spawn(args, "out")?, "out")?;
        self.note(&format!("omo {}  # exit {}", args.join(" "), ran.code));
        Ok(ran)
    }

    fn spawn(&self, args: &[&str], log: &str) -> Outcome<Child> {
        let sink = |ext: &str| {
            OsFile::create(self.dir.join(format!("{log}.{ext}"))).context("cannot log omo")
        };
        Ok(Command::new(&self.omo)
            .args(args)
            .current_dir(&self.dir)
            .env_remove("OMO_SIGNING_KEY")
            .stdin(Stdio::null())
            .stdout(sink("stdout")?)
            .stderr(sink("stderr")?)
            .spawn()
            .context("cannot start omo")?)
    }

    fn collect(&self, mut child: Child, log: &str) -> Outcome<Ran> {
        let started = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().context("cannot wait for omo")? {
                break status;
            }
            if started.elapsed() > PATIENCE {
                child.kill().context("cannot kill omo")?;
                child.wait().context("cannot wait for omo")?;
                return broken("omo hangs", self.transcript());
            }
            std::thread::sleep(Duration::from_micros(200));
        };
        let read = |ext: &str| -> Outcome<String> {
            let bytes = fs::read_bytes(self.dir.join(format!("{log}.{ext}")))?;
            Ok(String::from_utf8_lossy(&bytes).into_owned())
        };
        let ran = Ran {
            code: status.code().unwrap_or(-1),
            stdout: read("stdout")?,
            stderr: read("stderr")?,
        };
        if crashed(status) {
            return broken("omo crashes", ran.stderr);
        }
        Ok(ran)
    }

    /// Start a command and kill it `after` that long, if it still runs.
    fn kill_after(&self, args: &[&str], after: Duration) -> Outcome {
        self.note(&format!(
            "omo {} & sleep {:.6}; kill -9 $!; wait",
            args.join(" "),
            after.as_secs_f64()
        ));
        let mut child = self.spawn(args, "killed")?;
        std::thread::sleep(after);
        child.kill().context("cannot kill omo")?;
        child.wait().context("cannot wait for omo")?;
        Ok(())
    }
}

/// A panic exits 101; a signal leaves no code.
fn crashed(status: ExitStatus) -> bool {
    matches!(status.code(), None | Some(101))
}

fn own((path, file): (&String, &File)) -> (String, File) {
    (path.clone(), file.clone())
}

/// Rebuild the changes from `from` up on what is below them now. False if one of
/// them does not apply cleanly.
fn replay(agent: &mut Agent, from: usize) -> bool {
    for at in from..agent.stack.len() {
        let below = agent.below(at).clone();
        let change = &mut agent.stack[at];
        let (base, tip) = &change.edit;
        let Merged::Clean(tree) = model::merge(base, &below, tip, Take::Onto) else {
            return false;
        };
        change.tree = tree;
    }
    true
}

/// What an edit does to a file.
enum Edit {
    Write(File),
    Delete,
}

/// The edit `verb` makes to `path` in `tree`, if it makes sense there. The
/// arguments from `first` are the file, then a slot and a value, or a value
/// alone.
fn edited(tree: &Tree, path: &str, verb: Verb, step: &Step, first: usize) -> Option<Edit> {
    let old = tree.get(path);
    let rust = model::is_rust(path);
    let value = step.arg(first + 1, VALUES);
    let text = |file: &File| match &file.body {
        Body::Bytes(bytes) => Text::parse(rust, bytes),
        Body::Link(_) => None,
    };
    let exec = old.is_some_and(|file| file.exec);
    let bytes = |bytes| {
        let body = Body::Bytes(bytes);
        Some(Edit::Write(File { body, exec }))
    };
    match verb {
        Verb::Slot => {
            let mut text = text(old?)?;
            let at = step.arg(first + 1, SLOTS);
            text.slots[at] = model::slot(rust, at, step.arg(first + 2, VALUES));
            bytes(text.render(rust))
        }
        Verb::Newline => {
            let mut text = text(old?)?;
            text.newline = !text.newline;
            bytes(text.render(rust))
        }
        Verb::Create => bytes(Text::new(rust, value).render(rust)),
        Verb::Binary => bytes(vec![0, 0xff, u8::try_from(value).unwrap_or(0), b'\n']),
        Verb::Link => Some(Edit::Write(File {
            body: Body::Link(format!("target {value}")),
            exec: false,
        })),
        Verb::Exec => {
            let mut file = old?.clone();
            if matches!(file.body, Body::Link(_)) {
                return None;
            }
            file.exec = !file.exec;
            Some(Edit::Write(file))
        }
        Verb::Delete => old.map(|_| Edit::Delete),
        _ => None,
    }
}
