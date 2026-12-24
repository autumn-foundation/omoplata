//! Findings of the nightly run: written to disk by the task that made them, and
//! filed as GitHub issues by `cargo xtask report-findings`.
//!
//! A finding's title names the promise that broke, not the case that broke it.
//! So a bug that turns up every night has one open issue, not one per night.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use smop::prelude::*;

use crate::ws;

/// GitHub refuses issue bodies above 65,536 characters.
const BODY_LIMIT: usize = 60_000;

/// Something `omo` got wrong, and how to see it again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub title: String,
    pub body: String,
}

/// Where the tasks leave findings by default.
pub fn default_dir() -> PathBuf {
    ws::target_dir().join("findings")
}

impl Finding {
    /// Write the finding into `dir`, and return the file.
    pub fn save(&self, dir: &Path) -> Result<PathBuf> {
        let path = dir.join(format!("{}.md", slug(&self.title)));
        fs::write_with_parents(&path, format!("# {}\n\n{}", self.title, self.body))?;
        Ok(path)
    }

    fn load(path: &Path) -> Result<Self> {
        let text = fs::read_string(path)?;
        let (title, body) = text
            .strip_prefix("# ")
            .and_then(|rest| rest.split_once("\n\n"))
            .with_context(|| format!("{} is not a finding", path.display()))?;
        Ok(Self {
            title: title.into(),
            body: body.into(),
        })
    }
}

fn slug(title: &str) -> String {
    let dashed: String = title
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let words: Vec<&str> = dashed.split('-').filter(|w| !w.is_empty()).collect();
    words.join("-")
}

/// File every finding in `dir` that has no open issue yet.
pub fn report(dir: &Path, dry_run: bool) -> Result<()> {
    let findings = load_all(dir)?;
    if findings.is_empty() {
        println!("no findings in {}", dir.display());
        return Ok(());
    }
    let open = if dry_run { Vec::new() } else { open_titles()? };
    for finding in findings {
        if open.contains(&finding.title) {
            println!("already open: {}", finding.title);
            continue;
        }
        let body = issue_body(&finding.body, run_url().as_deref());
        if dry_run {
            println!("would file: {}\n\n{body}", finding.title);
            continue;
        }
        let url = sh::cmd("gh")
            .args(["api", "repos/{owner}/{repo}/issues", "--jq", ".html_url"])
            .args(["-f", &format!("title={}", finding.title)])
            .args(["-f", "labels[]=bug", "-F", "body=@-"])
            .stdin(body)
            .output()?;
        println!("filed: {} {}", finding.title, url.trim());
    }
    Ok(())
}

fn load_all(dir: &Path) -> Result<Vec<Finding>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)?
        .map(|entry| Ok(entry?.path()))
        .collect::<Result<_>>()?;
    paths.retain(|path| path.extension().is_some_and(|ext| ext == "md"));
    paths.sort();
    paths.iter().map(|path| Finding::load(path)).collect()
}

/// Titles of the open issues labelled `bug`.
fn open_titles() -> Result<Vec<String>> {
    let mut titles = Vec::new();
    for page in 1.. {
        let query = format!(
            "repos/{{owner}}/{{repo}}/issues?state=open&labels=bug&per_page=100&page={page}"
        );
        let found = sh::cmd("gh")
            .args(["api", &query, "--jq", ".[].title"])
            .output_lines()?;
        let last = found.len() < 100;
        titles.extend(found);
        if last {
            break;
        }
    }
    Ok(titles)
}

/// The workflow run this is part of, if any.
fn run_url() -> Option<String> {
    let var = |name| std::env::var(name).ok();
    Some(format!(
        "{}/{}/actions/runs/{}",
        var("GITHUB_SERVER_URL")?,
        var("GITHUB_REPOSITORY")?,
        var("GITHUB_RUN_ID")?
    ))
}

/// `body`, cut to what GitHub takes, with a link to the run.
fn issue_body(body: &str, run: Option<&str>) -> String {
    let mut out: String = body.chars().take(BODY_LIMIT).collect();
    if out.len() < body.len() {
        // The cut may be inside a code block; close it so that the note shows.
        out.push_str("\n```\n\nCut here. The run's artifact has the rest.\n");
    }
    if let Some(run) = run {
        let _ = write!(out, "\nFound by the nightly run: {run}\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(title: &str) -> Finding {
        Finding {
            title: title.into(),
            body: "Replay it.\n\n```\ngc\n```\n".into(),
        }
    }

    #[test]
    fn findings_survive_the_disk_and_one_title_is_one_file() {
        let dir = fs::temp_dir().unwrap();
        let (a, b) = (finding("Fuzz: a, b"), finding("Fuzz: c"));
        a.save(dir.path()).unwrap();
        a.save(dir.path()).unwrap();
        b.save(dir.path()).unwrap();
        fs::write_string(dir.path().join("other.txt"), "x").unwrap();
        assert_eq!(load_all(dir.path()).unwrap(), [a, b]);
    }

    #[test]
    fn no_directory_means_no_findings() {
        let dir = fs::temp_dir().unwrap();
        let none = dir.path().join("none");
        assert_eq!(load_all(&none).unwrap(), []);
        report(&none, false).unwrap();
    }

    #[test]
    fn a_long_body_is_cut_and_the_run_is_named() {
        let body = issue_body(&"é".repeat(BODY_LIMIT + 1), Some("https://run"));
        assert!(body.chars().count() < 65_536);
        assert!(body.contains("Cut here") && body.contains("https://run"));
        assert_eq!(issue_body("short", None), "short");
    }
}
