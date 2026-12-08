//! `omo conflicts` (repository mode) and `omo resolve` — finding and resolving
//! carried conflict values in a queue's landed state (§5.4, issues #33 and
//! #35, ADR-0011).
//!
//! A permissive queue lands work that carries conflict values: its
//! `reconciled/<queue>` head holds `<<<<<<<` / `=======` / `>>>>>>>` blocks
//! whose left side is the landed mainline (*onto*) and whose right side is the
//! incoming change (*mine*). This module lists those values without a
//! workspace, shows the three versions behind one of them, and resolves it:
//!
//! 1. materialize `reconciled/<queue>` into a scratch directory;
//! 2. splice the chosen resolution over exactly that value
//!    ([`omoplata_drivers::resolve::resolve_value`], Verus model R1-R4);
//! 3. snapshot the result and record an [`OpKind::Resolve`] operation that
//!    makes it the tip of a fresh `resolve/<queue>/<seq>` change — refused if
//!    the head moved since step 1;
//! 4. submit that change and land it through the queue's normal gates;
//! 5. re-materialize the new head from the object store and check the value is
//!    gone.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::{Subcommand, ValueEnum};
use omoplata_drivers::resolve::{carried_values, definition_text, resolve_value, Resolution, Side};
use omoplata_drivers::rust::ConflictValue;
use omoplata_identity::{ChangeId, CommitId, Submission, SubmissionId};
use omoplata_store::{ObjectId, Repository};
use omoplata_work::{
    load_provenance, save_provenance, value_key, ConflictProvenance, OpKind, OpLog, QueueRegistry,
};
use serde::Serialize;

use crate::report::{self, MalformedJson, ValueJson, ValuesJson};
use crate::{exit, land_core, oplog_path, read_tree_files, save_submission};

/// `omo resolve …` subcommands.
#[derive(Debug, Subcommand)]
pub(crate) enum ResolveCommand {
    /// List every carried conflict value in the landed queue heads:
    /// `[queue] file definition lines a-b`. Exit 0 none, 3 some, 2 error.
    List {
        /// Only this queue's reconciled head.
        #[arg(long)]
        queue: Option<String>,
        /// Print machine-readable JSON on stdout.
        #[arg(long)]
        json: bool,
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Show the base, onto (landed mainline) and mine (incoming change)
    /// versions of one carried value.
    Show {
        /// Tree-relative path of the file carrying the value.
        path: String,
        /// Pick the value inside this definition (e.g. `greeting`, `Q::len`).
        #[arg(long = "def", value_name = "DEFINITION")]
        definition: Option<String>,
        /// Pick the value by its 0-based index within the file.
        #[arg(long)]
        index: Option<usize>,
        /// Queue whose reconciled head carries the value.
        #[arg(long, default_value = "trunk")]
        queue: String,
        /// Print machine-readable JSON on stdout.
        #[arg(long)]
        json: bool,
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Resolve one carried value: take a side or supply an edit, record the
    /// resolution in the op log, land it through the queue, and verify it.
    Apply {
        /// Tree-relative path of the file carrying the value.
        path: String,
        /// Pick the value inside this definition (e.g. `greeting`, `Q::len`).
        #[arg(long = "def", value_name = "DEFINITION")]
        definition: Option<String>,
        /// Pick the value by its 0-based index within the file.
        #[arg(long)]
        index: Option<usize>,
        /// Keep one side verbatim: `onto` (landed mainline, the left side) or
        /// `mine` (incoming change, the right side).
        #[arg(
            long,
            value_enum,
            conflicts_with = "with",
            required_unless_present = "with"
        )]
        take: Option<Take>,
        /// Replace the value's whole marker block with this file's contents
        /// (`-` reads stdin).
        #[arg(long, value_name = "FILE")]
        with: Option<PathBuf>,
        /// Allow an empty resolution, which deletes the value outright.
        #[arg(long)]
        allow_delete: bool,
        /// Record and submit the resolution pending review instead of
        /// approving and landing it now.
        #[arg(long)]
        pending: bool,
        /// Who resolved it (recorded as the submission author and approver).
        #[arg(long)]
        by: Option<String>,
        /// Queue whose reconciled head carries the value.
        #[arg(long, default_value = "trunk")]
        queue: String,
        /// Print machine-readable JSON on stdout.
        #[arg(long)]
        json: bool,
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
}

/// Which side `omo resolve apply --take` keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum Take {
    /// The landed mainline (the block's left side).
    Onto,
    /// The incoming change (the block's right side).
    Mine,
}

impl Take {
    fn side(self) -> Side {
        match self {
            Take::Onto => Side::Left,
            Take::Mine => Side::Right,
        }
    }
}

/// Dispatch `omo resolve`.
pub(crate) fn run(action: ResolveCommand) -> anyhow::Result<i32> {
    match action {
        ResolveCommand::List { queue, json, repo } => cmd_list(repo, queue.as_deref(), None, json),
        ResolveCommand::Show {
            path,
            definition,
            index,
            queue,
            json,
            repo,
        } => cmd_show(repo, &queue, &path, &Selector { definition, index }, json),
        ResolveCommand::Apply {
            path,
            definition,
            index,
            take,
            with,
            allow_delete,
            pending,
            by,
            queue,
            json,
            repo,
        } => {
            let resolution = match (take, with) {
                (Some(take), _) => Resolution::Take(take.side()),
                (None, Some(file)) => Resolution::Replace(read_replacement(&file)?),
                (None, None) => anyhow::bail!("pass --take onto|mine or --with <file>"),
            };
            cmd_apply(
                repo,
                &ApplyArgs {
                    queue,
                    path,
                    selector: Selector { definition, index },
                    resolution,
                    allow_delete,
                    pending,
                    by,
                    json,
                },
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Scanning
// ---------------------------------------------------------------------------

/// A scratch directory under `.omoplata/tmp/`, removed on drop.
fn scratch(repo: &Repository) -> anyhow::Result<tempfile::TempDir> {
    let tmp = repo.control_dir().join("tmp");
    std::fs::create_dir_all(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
    tempfile::Builder::new()
        .prefix("resolve-")
        .tempdir_in(&tmp)
        .context("creating a scratch directory")
}

/// The `reconciled/<queue>` heads in `refs`, as `queue -> tree`, optionally
/// restricted to one queue.
fn reconciled_heads(
    refs: &BTreeMap<String, CommitId>,
    only: Option<&str>,
) -> anyhow::Result<BTreeMap<String, ObjectId>> {
    let mut heads = BTreeMap::new();
    for (name, commit) in refs {
        let Some(queue) = name.strip_prefix("reconciled/") else {
            continue;
        };
        if only.is_some_and(|q| q != queue) {
            continue;
        }
        let oid = commit
            .as_str()
            .parse::<ObjectId>()
            .map_err(|e| anyhow::anyhow!("{name} points at an invalid tree id: {e}"))?;
        heads.insert(queue.to_owned(), oid);
    }
    Ok(heads)
}

/// Materialize `tree` into a fresh scratch directory and read its text files.
fn materialize_files(
    repo: &Repository,
    tree: &ObjectId,
) -> anyhow::Result<(tempfile::TempDir, BTreeMap<String, String>)> {
    let dir = scratch(repo)?;
    omoplata_work::materialize(repo, tree, dir.path())?;
    let files = read_tree_files(dir.path());
    Ok((dir, files))
}

/// Every value carried by the landed queue heads, plus the files whose
/// markers are malformed.
/// How many conflict values `queue`'s reconciled head carries now.
pub(crate) fn carried_in_queue(repo: &Repository, queue: &str) -> anyhow::Result<usize> {
    Ok(scan_repo(repo, Some(queue), None)?.count)
}

fn scan_repo(
    repo: &Repository,
    only_queue: Option<&str>,
    only_path: Option<&str>,
) -> anyhow::Result<ValuesJson> {
    let log = OpLog::load(oplog_path(repo))?;
    let heads = reconciled_heads(&log.refs_now(), only_queue)?;
    if let Some(q) = only_queue {
        if !heads.contains_key(q) {
            // A queue that has never landed carries nothing; but a typo should
            // not read as "clean".
            let registry = QueueRegistry::load(QueueRegistry::path_in(repo))?;
            registry.resolve(q)?;
        }
    }
    let mut values = Vec::new();
    let mut malformed = Vec::new();
    for (queue, tree) in &heads {
        let (_dir, files) = materialize_files(repo, tree)?;
        for (path, text) in &files {
            if only_path.is_some_and(|p| p != path) {
                continue;
            }
            match carried_values(path, text) {
                Some(found) => values.extend(
                    found
                        .iter()
                        .enumerate()
                        .map(|(i, v)| value_json(Some(queue), path, i, v)),
                ),
                None => malformed.push(MalformedJson {
                    queue: Some(queue.clone()),
                    path: path.clone(),
                }),
            }
        }
    }
    Ok(ValuesJson {
        count: values.len(),
        values,
        malformed,
    })
}

fn value_json(queue: Option<&str>, path: &str, index: usize, v: &ConflictValue) -> ValueJson {
    ValueJson {
        queue: queue.map(str::to_owned),
        path: path.to_owned(),
        index,
        definition: v.definition.clone(),
        line: v.line,
        end_line: v.end_line,
        onto_lines: v.left.len(),
        mine_lines: v.right.len(),
    }
}

fn values_exit(found: &ValuesJson) -> i32 {
    if found.count > 0 {
        exit::CARRIED
    } else {
        exit::OK
    }
}

fn print_values_text(found: &ValuesJson) {
    if found.count == 0 && found.malformed.is_empty() {
        println!("no conflict values");
    }
    for v in &found.values {
        let definition = v.definition.as_deref().unwrap_or("(between definitions)");
        let queue = v.queue.as_deref().unwrap_or("-");
        println!(
            "[{queue}] {} {definition} lines {}-{} (index {}): {} line(s) onto | {} line(s) mine",
            v.path, v.line, v.end_line, v.index, v.onto_lines, v.mine_lines
        );
    }
    for m in &found.malformed {
        eprintln!(
            "[{}] {}: malformed conflict markers (skipped)",
            m.queue.as_deref().unwrap_or("-"),
            m.path
        );
    }
    if found.count > 0 {
        eprintln!("{} conflict value(s) carried", found.count);
    }
}

/// `omo resolve list` (and `omo conflicts --repo/--queue`).
fn cmd_list(
    repo: Option<PathBuf>,
    queue: Option<&str>,
    path: Option<&str>,
    json: bool,
) -> anyhow::Result<i32> {
    let repo = Repository::open(crate::resolve(repo)?)?;
    let found = scan_repo(&repo, queue, path)?;
    if json {
        report::print_json(&found)?;
    } else {
        print_values_text(&found);
    }
    Ok(values_exit(&found))
}

/// `omo conflicts [<path>] [--repo R] [--queue Q] [--json]`.
///
/// Without `--repo`/`--queue` and with a path, scans that working file (the
/// original behavior, text format unchanged). Otherwise scans the landed queue
/// heads repo-wide. Exit 0 none, 3 some, 2 error.
pub(crate) fn cmd_conflicts(
    path: Option<PathBuf>,
    repo: Option<PathBuf>,
    queue: Option<&str>,
    json: bool,
) -> anyhow::Result<i32> {
    let Some(file) = path.as_ref().filter(|_| repo.is_none() && queue.is_none()) else {
        let rel = path.map(|p| p.to_string_lossy().into_owned());
        return cmd_list(repo, queue, rel.as_deref(), json);
    };
    let text =
        std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    let name = file.to_string_lossy();
    let values = carried_values(&name, &text)
        .with_context(|| format!("{}: malformed conflict markers", file.display()))?;
    let found = ValuesJson {
        count: values.len(),
        values: values
            .iter()
            .enumerate()
            .map(|(i, v)| value_json(None, &name, i, v))
            .collect(),
        malformed: Vec::new(),
    };
    if json {
        report::print_json(&found)?;
        return Ok(values_exit(&found));
    }
    if values.is_empty() {
        println!("no conflict values");
        return Ok(exit::OK);
    }
    for v in &values {
        let definition = v.definition.as_deref().unwrap_or("(between definitions)");
        println!(
            "{definition}  line {}: {} line(s) left | {} line(s) right",
            v.line,
            v.left.len(),
            v.right.len()
        );
    }
    eprintln!("{} conflict value(s) carried", values.len());
    Ok(exit::CARRIED)
}

// ---------------------------------------------------------------------------
// Selecting one value
// ---------------------------------------------------------------------------

/// How the resolver names one value in a file.
struct Selector {
    definition: Option<String>,
    index: Option<usize>,
}

/// Pick one value from `values` by `--index`, else `--def`, else the only one.
fn select<'a>(
    values: &'a [ConflictValue],
    sel: &Selector,
    path: &str,
) -> anyhow::Result<(usize, &'a ConflictValue)> {
    let describe = || {
        values
            .iter()
            .enumerate()
            .map(|(i, v)| {
                format!(
                    "  index {i}: {} lines {}-{}",
                    v.definition.as_deref().unwrap_or("(between definitions)"),
                    v.line,
                    v.end_line
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    if values.is_empty() {
        anyhow::bail!("{path} carries no conflict values");
    }
    if let Some(i) = sel.index {
        let v = values.get(i).with_context(|| {
            format!(
                "{path} has no value at index {i}; it carries:\n{}",
                describe()
            )
        })?;
        if let Some(d) = &sel.definition {
            anyhow::ensure!(
                v.definition.as_deref() == Some(d.as_str()),
                "value {i} in {path} is not inside {d}; it carries:\n{}",
                describe()
            );
        }
        return Ok((i, v));
    }
    let matching: Vec<(usize, &ConflictValue)> = values
        .iter()
        .enumerate()
        .filter(|(_, v)| {
            sel.definition
                .as_deref()
                .is_none_or(|d| v.definition.as_deref() == Some(d))
        })
        .collect();
    match matching.as_slice() {
        [one] => Ok(*one),
        [] => anyhow::bail!(
            "no value in {path} is inside {}; it carries:\n{}",
            sel.definition.as_deref().unwrap_or("?"),
            describe()
        ),
        _ => anyhow::bail!(
            "{path} carries several matching values; pick one with --index:\n{}",
            describe()
        ),
    }
}

/// The reconciled head of `queue` and the text of `path` in it.
struct Located {
    head: ObjectId,
    dir: tempfile::TempDir,
    text: String,
    values: Vec<ConflictValue>,
}

fn locate(repo: &Repository, queue: &str, path: &str) -> anyhow::Result<Located> {
    let log = OpLog::load(oplog_path(repo))?;
    let heads = reconciled_heads(&log.refs_now(), Some(queue))?;
    let head = heads
        .get(queue)
        .cloned()
        .with_context(|| format!("queue {queue} has no reconciled head (nothing landed yet)"))?;
    let dir = scratch(repo)?;
    omoplata_work::materialize(repo, &head, dir.path())?;
    let file = dir.path().join(path);
    let text = std::fs::read_to_string(&file)
        .with_context(|| format!("reconciled/{queue} has no text file {path}"))?;
    let values = carried_values(path, &text)
        .with_context(|| format!("{path} in reconciled/{queue}: malformed conflict markers"))?;
    Ok(Located {
        head,
        dir,
        text,
        values,
    })
}

// ---------------------------------------------------------------------------
// show
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct ShowJson {
    #[serde(flatten)]
    value: ValueJson,
    /// The change whose landing produced the value, when recorded.
    change: Option<String>,
    /// The definition in the common ancestor, when recorded and present there.
    base: Option<String>,
    /// Whether provenance (the base and producing change) was recorded.
    provenance: bool,
    onto: Vec<String>,
    mine: Vec<String>,
}

fn cmd_show(
    repo: Option<PathBuf>,
    queue: &str,
    path: &str,
    sel: &Selector,
    json: bool,
) -> anyhow::Result<i32> {
    let repo = Repository::open(crate::resolve(repo)?)?;
    let found = locate(&repo, queue, path)?;
    let (index, v) = select(&found.values, sel, path)?;
    let prov = load_provenance(&repo, &v.left, &v.right);
    let out = ShowJson {
        value: value_json(Some(queue), path, index, v),
        change: prov.as_ref().map(|p| p.change.clone()),
        base: prov.as_ref().and_then(|p| p.base.clone()),
        provenance: prov.is_some(),
        onto: v.left.clone(),
        mine: v.right.clone(),
    };
    if json {
        report::print_json(&out)?;
        return Ok(exit::CARRIED);
    }
    let definition = v.definition.as_deref().unwrap_or("(between definitions)");
    println!(
        "{path} {definition} in reconciled/{queue}, lines {}-{} (index {index})",
        v.line, v.end_line
    );
    println!("--- base (common ancestor)");
    match (&out.base, out.provenance) {
        (Some(base), _) => println!("{base}"),
        (None, true) => println!("(absent: the definition did not exist in the base)"),
        (None, false) => println!("(not recorded: this value predates provenance tracking)"),
    }
    println!("--- onto (landed mainline; left side)");
    for line in &v.left {
        println!("{line}");
    }
    match &out.change {
        Some(change) => println!("--- mine (incoming change {change}; right side)"),
        None => println!("--- mine (incoming change; right side)"),
    }
    for line in &v.right {
        println!("{line}");
    }
    eprintln!(
        "resolve with: omo resolve apply {path} --index {index} --queue {queue} \
         (--take onto | --take mine | --with <file>)"
    );
    Ok(exit::CARRIED)
}

// ---------------------------------------------------------------------------
// apply
// ---------------------------------------------------------------------------

struct ApplyArgs {
    queue: String,
    path: String,
    selector: Selector,
    resolution: Resolution,
    allow_delete: bool,
    pending: bool,
    by: Option<String>,
    json: bool,
}

#[derive(Debug, Serialize)]
struct ApplyJson {
    queue: String,
    path: String,
    definition: Option<String>,
    choice: String,
    change: String,
    submission: String,
    op_seq: u64,
    /// Whether the resolution was landed (false with `--pending`).
    landed: bool,
    land: Option<report::LandJson>,
    /// Whether a fresh materialization confirmed the value is gone.
    verified: bool,
    /// Values still carried by the queue's reconciled head afterwards.
    remaining: Option<usize>,
}

fn read_replacement(file: &Path) -> anyhow::Result<Vec<String>> {
    let text = if file == Path::new("-") {
        let mut buf = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)
            .context("reading the replacement from stdin")?;
        buf
    } else {
        std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?
    };
    Ok(text.lines().map(str::to_owned).collect())
}

fn choice_label(resolution: &Resolution) -> &'static str {
    match resolution {
        Resolution::Take(Side::Left) => "take onto",
        Resolution::Take(Side::Right) => "take mine",
        Resolution::Replace(_) => "edit",
    }
}

/// Re-materialize `reconciled/<queue>` from the object store and check that
/// `value` is gone from `path`. Returns the head that was checked.
fn verify_cleared(
    repo: &Repository,
    queue: &str,
    path: &str,
    value: &ConflictValue,
) -> anyhow::Result<ObjectId> {
    let head_ref = format!("reconciled/{queue}");
    let log = OpLog::load(oplog_path(repo))?;
    let new_head = reconciled_heads(&log.refs_now(), Some(queue))?
        .remove(queue)
        .with_context(|| format!("{head_ref} vanished after landing"))?;
    let (_fresh, files) = materialize_files(repo, &new_head)?;
    let still = files.get(path).map_or(Ok(Vec::new()), |text| {
        carried_values(path, text)
            .with_context(|| format!("{path} in the new {head_ref}: malformed conflict markers"))
    })?;
    let key = value_key(&value.left, &value.right);
    anyhow::ensure!(
        !still.iter().any(|v| value_key(&v.left, &v.right) == key),
        "{head_ref} ({new_head}) still carries the value"
    );
    Ok(new_head)
}

fn cmd_apply(repo: Option<PathBuf>, args: &ApplyArgs) -> anyhow::Result<i32> {
    let repo = Repository::open(crate::resolve(repo)?)?;
    let queue = args.queue.as_str();
    let path = args.path.as_str();
    // Fail early on an unknown queue.
    QueueRegistry::load(QueueRegistry::path_in(&repo))?.resolve(queue)?;

    // 1-2. Materialize the head and splice the resolution over one value.
    let found = locate(&repo, queue, path)?;
    let (index, value) = select(&found.values, &args.selector, path)?;
    let resolved = resolve_value(&found.text, index, &args.resolution, args.allow_delete)
        .with_context(|| format!("resolving {path} value {index}"))?;
    std::fs::write(found.dir.path().join(path), &resolved)
        .with_context(|| format!("writing the resolved {path}"))?;
    let tree = omoplata_work::snapshot(&repo, found.dir.path())?;

    // 3. Record the resolution, refusing if the head moved under us.
    let choice = choice_label(&args.resolution);
    let head_ref = format!("reconciled/{queue}");
    let expected = CommitId::new(found.head.to_string());
    let recorded = OpLog::mutate_locked(&repo, |log| {
        if log.refs_now().get(&head_ref) != Some(&expected) {
            return Ok(None);
        }
        let seq = log.next_seq();
        let change = ChangeId::new(format!("resolve/{queue}/{seq}"));
        log.append(
            OpKind::Resolve {
                queue: queue.to_owned(),
                path: path.to_owned(),
                definition: value.definition.clone(),
                choice: choice.to_owned(),
                change: change.clone(),
                parent: None,
                tree: CommitId::new(tree.to_string()),
            },
            Some(format!("resolve {path} ({choice})")),
        );
        Ok(Some((seq, change)))
    })?;
    let Some((seq, change)) = recorded else {
        anyhow::bail!(
            "{head_ref} moved while resolving (another landing?); nothing was recorded — re-run"
        );
    };

    // 4. Submit, and land unless the resolver asked for review first.
    let author = args.by.clone().unwrap_or_else(|| "resolver".to_owned());
    let sub_id = format!("resolve-{queue}-{seq}");
    let at = value
        .definition
        .as_deref()
        .map_or_else(|| path.to_owned(), |d| format!("{path} {d}"));
    let mut sub = Submission::new(
        SubmissionId::new(&sub_id),
        format!("resolve {at} ({choice})"),
        vec![change.clone()],
        author.clone(),
    );
    if !args.pending {
        sub.approve(&author);
    }
    save_submission(&repo, &sub)?;

    let mut out = ApplyJson {
        queue: queue.to_owned(),
        path: path.to_owned(),
        definition: value.definition.clone(),
        choice: choice.to_owned(),
        change: change.to_string(),
        submission: sub_id.clone(),
        op_seq: seq,
        landed: false,
        land: None,
        verified: false,
        remaining: None,
    };
    if args.pending {
        if args.json {
            report::print_json(&out)?;
        } else {
            println!("recorded resolution of {at} ({choice}) as change {change}, op #{seq}");
            println!("submitted {sub_id} pending review; after approval land it with:");
            println!("  omo approve {sub_id} && omo land {sub_id} --queue {queue}");
        }
        return Ok(exit::OK);
    }

    let land = land_core(&repo, std::slice::from_ref(&sub_id), queue)?;

    // 5. Verify from a fresh materialization of the new head.
    let new_head = verify_cleared(&repo, queue, path, value)
        .with_context(|| format!("verifying the resolution of {at}"))?;
    out.landed = true;
    out.verified = true;
    out.remaining = Some(land.rec.carried);
    out.land = Some(report::LandJson::from(&land));

    if args.json {
        report::print_json(&out)?;
    } else {
        println!("resolved {at} in {head_ref} ({choice}) as change {change}, op #{seq}");
        for (id, message) in &land.landed {
            println!("landed submission {id}: {message}");
        }
        println!(
            "verified: a fresh materialization of {head_ref} ({new_head}) no longer carries it; \
             {} value(s) remain in the queue",
            land.rec.carried
        );
    }
    Ok(exit::OK)
}

// ---------------------------------------------------------------------------
// Provenance (called from reconciliation)
// ---------------------------------------------------------------------------

/// Record base/onto/mine for each value that merging `change` into `path`
/// newly produced (values already present in `left` rode through and keep
/// their original record). Best effort: a failure to write only costs
/// `omo resolve show` the base, so it warns instead of failing the landing.
pub(crate) fn record_provenance(
    repo: &Repository,
    queue: &str,
    change: &ChangeId,
    path: &str,
    base: &str,
    left: &str,
    merged: &str,
) {
    let Some(values) = carried_values(path, merged) else {
        return;
    };
    let before: std::collections::BTreeSet<String> = carried_values(path, left)
        .unwrap_or_default()
        .iter()
        .map(|v| value_key(&v.left, &v.right))
        .collect();
    let is_rust = Path::new(path)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("rs"));
    for v in values {
        if before.contains(&value_key(&v.left, &v.right)) {
            continue;
        }
        let base_def = match (&v.definition, is_rust) {
            (Some(d), true) => definition_text(base, d),
            _ => None,
        };
        let record = ConflictProvenance {
            queue: queue.to_owned(),
            path: path.to_owned(),
            definition: v.definition,
            change: change.to_string(),
            base: base_def,
            onto: v.left,
            mine: v.right,
        };
        if let Err(e) = save_provenance(repo, &record) {
            eprintln!("warning: could not record conflict provenance for {path}: {e}");
        }
    }
}
