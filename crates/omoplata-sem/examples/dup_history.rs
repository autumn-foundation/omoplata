//! Which flags `omo dup` would raise between past pairs of git changes
//! (ADR-0038). Used to measure its precision; see `bench/dup/README.md`.
//!
//! Usage: `dup_history <repo> <threshold> <name>=<base>..<head>...`, or with
//! `--show` after the threshold to print the source of both sides too.

use std::process::Command;

use omoplata_sem::{
    duplicate_work, new_definitions, FileEdit, HashingEmbedder, NewDefinition, IN_FLIGHT_DIM,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1).peekable();
    let (Some(repo), Some(threshold)) = (args.next(), args.next()) else {
        return Err(
            "usage: dup_history <repo> <threshold> [--show] <name>=<base>..<head>...".into(),
        );
    };
    let threshold: f32 = threshold.parse()?;
    let show = args.next_if_eq("--show").is_some();
    let embedder = HashingEmbedder::new(IN_FLIGHT_DIM);

    let (mut names, mut heads, mut written) = (Vec::new(), Vec::new(), Vec::new());
    for arg in args {
        let parsed = arg
            .split_once('=')
            .and_then(|(name, range)| Some((name, range.split_once("..")?)));
        let (name, (base, head)) = parsed.ok_or_else(|| format!("bad change {arg:?}"))?;
        let edits = edits(&repo, base, head)?;
        written.push(new_definitions(&embedder, &edits, threshold)?);
        names.push(name.to_owned());
        heads.push(head.to_owned());
    }
    let total: usize = written.iter().map(Vec::len).sum();
    eprintln!("{total} new definitions in {} changes", written.len());

    for flag in duplicate_work(&written, threshold) {
        let (l, r) = (flag.left, flag.right);
        let (x, y) = (&written[l.0][l.1], &written[r.0][r.1]);
        println!(
            "{:.3}\t{}\t{}\t{}\t{}",
            flag.score,
            names[l.0],
            label(x),
            names[r.0],
            label(y)
        );
        if show {
            for (head, d) in [(&heads[l.0], x), (&heads[r.0], y)] {
                let text = git(&repo, &["show", &format!("{head}:{}", d.path)])?;
                println!("{}\n", text.get(d.def.byte_range.clone()).unwrap_or(""));
            }
        }
    }
    Ok(())
}

fn label(d: &NewDefinition) -> String {
    format!("{}:{}", d.path, d.def.path)
}

fn edits(repo: &str, base: &str, head: &str) -> Result<Vec<FileEdit>> {
    let list = git(
        repo,
        &[
            "diff",
            "--no-renames",
            "--name-status",
            base,
            head,
            "--",
            "*.rs",
        ],
    )?;
    list.lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(status, path)| {
            let at = |rev: &str| git(repo, &["show", &format!("{rev}:{path}")]);
            Ok(FileEdit {
                path: path.to_owned(),
                old: if status == "A" {
                    vec![]
                } else {
                    vec![at(base)?]
                },
                new: if status == "D" { None } else { Some(at(head)?) },
            })
        })
        .collect()
}

fn git(repo: &str, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned().into());
    }
    Ok(String::from_utf8(out.stdout)?)
}
