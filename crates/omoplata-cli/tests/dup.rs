//! `omo dup` between workspaces (ADR-0038): only what each one newly wrote is
//! compared, so code that all of them have is never flagged.

use assert_cmd::Command;
use predicates::prelude::*;
use std::path::{Path, PathBuf};
use tempfile::{tempdir, TempDir};

const NONE: &str = "no likely duplicate definitions\n";

fn omo(root: &Path, args: &[&str]) -> assert_cmd::assert::Assert {
    Command::cargo_bin("omo")
        .unwrap()
        .args(args)
        .arg("--repo")
        .arg(root)
        .assert()
        .success()
}

fn dup(root: &Path) -> String {
    String::from_utf8(omo(root, &["dup"]).get_output().stdout.clone()).unwrap()
}

/// A function that reads a file of `unit`s; the same job whatever its name.
fn reader(name: &str, unit: &str) -> String {
    format!(
        "pub fn {name}(path: &Path) -> Result<Vec<{unit}>, Error> {{\n    \
         let text = std::fs::read_to_string(path)?;\n    \
         let mut out = Vec::new();\n    \
         for line in text.lines() {{\n        out.push({unit}::parse(line)?);\n    }}\n    \
         Ok(out)\n}}\n"
    )
}

const SCALE: &str = "pub fn scale(points: &mut [Point], by: f64) {\n    \
     for p in points.iter_mut() {\n        p.x *= by;\n        p.y *= by;\n        \
     p.norm = (p.x * p.x + p.y * p.y).sqrt();\n        p.dirty = true;\n    }\n}\n";

struct Fixture {
    dir: TempDir,
}

impl Fixture {
    /// A repository whose trunk holds two readers and `scale` in `lib.rs`.
    fn new() -> Self {
        let dir = tempdir().unwrap();
        omo_init(dir.path());
        let this = Self { dir };
        this.workspace("seed", &[]);
        let lib = format!(
            "{}{}{SCALE}",
            reader("users", "User"),
            reader("groups", "User")
        );
        this.write("seed", "lib.rs", &lib);
        this.land("ws/seed", "seed-1");
        omo(this.root(), &["workspace", "remove", "seed"]);
        this
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn wc(&self, name: &str) -> PathBuf {
        self.root().join(format!("wc-{name}"))
    }

    fn workspace(&self, name: &str, extra: &[&str]) {
        let wc = self.wc(name);
        let mut args = vec!["workspace", "add", name, wc.to_str().unwrap()];
        args.extend_from_slice(extra);
        omo(self.root(), &args);
    }

    fn write(&self, name: &str, file: &str, content: &str) {
        std::fs::write(self.wc(name).join(file), content).unwrap();
    }

    fn append(&self, name: &str, file: &str, content: &str) {
        let old = std::fs::read_to_string(self.wc(name).join(file)).unwrap();
        self.write(name, file, &(old + content));
    }

    fn snapshot(&self, name: &str) {
        omo(self.root(), &["stack", "--workspace", name]);
    }

    fn land(&self, change: &str, sub: &str) {
        let name = change.trim_start_matches("ws/");
        self.snapshot(name);
        omo(self.root(), &["submit", sub, "--title", sub, change]);
        omo(self.root(), &["land", sub]);
    }
}

fn omo_init(root: &Path) {
    let mut cmd = Command::cargo_bin("omo").unwrap();
    cmd.arg("init").arg(root).assert().success();
}

#[test]
fn code_that_both_workspaces_have_is_not_flagged() {
    let f = Fixture::new();
    f.workspace("a", &["--from", "trunk"]);
    f.workspace("b", &["--from", "trunk"]);
    assert_eq!(dup(f.root()), NONE);
    // Each edits one of the two readers that were alike before.
    let lib = std::fs::read_to_string(f.wc("a").join("lib.rs")).unwrap();
    f.write("a", "lib.rs", &lib.replacen("Vec::new()", "vec![]", 1));
    f.write(
        "b",
        "lib.rs",
        &lib.replace("p.dirty = true", "p.dirty = by != 1.0"),
    );
    assert_eq!(dup(f.root()), NONE);
}

#[test]
fn the_same_job_written_twice_is_flagged_once() {
    let f = Fixture::new();
    f.workspace("a", &["--from", "trunk"]);
    f.workspace("b", &["--from", "trunk"]);
    f.append("a", "lib.rs", &reader("load_teams", "Team"));
    f.write(
        "b",
        "teams.rs",
        &format!("impl Teams {{\n{}}}\n", reader("read_teams", "Team")),
    );
    let out = dup(f.root());
    assert_eq!(out.lines().count(), 1, "{out}");
    assert!(
        out.contains("workspace a (lib.rs:load_teams) ~ workspace b (teams.rs:Teams::read_teams)"),
        "{out}"
    );
    // A snapshot does not hide it. Once one lands it is no longer in flight.
    f.snapshot("a");
    f.snapshot("b");
    assert_eq!(dup(f.root()), out);
    f.land("ws/a", "a-1");
    assert_eq!(dup(f.root()), NONE);
}

#[test]
fn moved_code_and_tests_are_not_flagged() {
    let f = Fixture::new();
    f.workspace("a", &["--from", "trunk"]);
    f.workspace("b", &["--from", "trunk"]);
    f.write("a", "lib.rs", &reader("users", "User"));
    f.write(
        "a",
        "scale.rs",
        &format!("{SCALE}#[test]\n{}", reader("reads", "Row")),
    );
    f.write(
        "b",
        "geometry.rs",
        &format!("{SCALE}#[test]\n{}", reader("loads", "Row")),
    );
    // `b` wrote its own `scale`, but `a` only moved the one trunk has.
    assert_eq!(dup(f.root()), NONE);
}

#[test]
fn a_workspace_started_from_another_does_not_repeat_its_work() {
    let f = Fixture::new();
    f.workspace("a", &["--from", "trunk"]);
    f.append("a", "lib.rs", &reader("load_teams", "Team"));
    f.snapshot("a");
    f.workspace("b", &["--from", "ws/a"]);
    // Both go on to edit it: still one piece of work, by `a`.
    let lib = std::fs::read_to_string(f.wc("b").join("lib.rs")).unwrap();
    let varied = |to| lib.replace("Team::parse(line)?", to);
    f.write("a", "lib.rs", &varied("Team::parse(line.trim())?"));
    f.write("b", "lib.rs", &varied("Team::parse(line)?.checked()?"));
    assert_eq!(dup(f.root()), NONE);
    // Expiry drops the version of `a` that `b` started from, but not that it did.
    f.snapshot("a");
    f.snapshot("b");
    omo(f.root(), &["op", "expire", "--keep", "0"]);
    assert_eq!(dup(f.root()), NONE);
    // What `b` adds itself is its own.
    f.append("b", "lib.rs", &reader("load_roles", "Role"));
    f.append("a", "lib.rs", &reader("read_roles", "Role"));
    let out = dup(f.root());
    assert_eq!(out.lines().count(), 1, "{out}");
    assert!(
        out.contains("read_roles") && out.contains("load_roles"),
        "{out}"
    );
}

#[test]
fn moving_work_taken_over_from_another_is_not_new() {
    let f = Fixture::new();
    f.workspace("a", &["--from", "trunk"]);
    f.write("a", "teams.rs", &reader("load_teams", "Team"));
    f.snapshot("a");
    f.workspace("b", &["--from", "ws/a"]);
    std::fs::rename(f.wc("b").join("teams.rs"), f.wc("b").join("readers.rs")).unwrap();
    assert_eq!(dup(f.root()), NONE);
}

#[test]
fn every_change_of_a_stack_is_compared() {
    let f = Fixture::new();
    f.workspace("a", &["--from", "trunk"]);
    f.append("a", "lib.rs", &reader("load_teams", "Team"));
    omo(f.root(), &["new", "upper", "--workspace", "a"]);
    f.write("a", "notes.txt", "on top\n");
    f.workspace("b", &["--from", "trunk"]);
    f.write("b", "teams.rs", &reader("read_teams", "Team"));
    let out = dup(f.root());
    assert_eq!(out.lines().count(), 1, "{out}");
    assert!(
        out.contains("workspace a, change ws/a (lib.rs:load_teams)"),
        "{out}"
    );
    // The trial records it under the change that has it, not the current one.
    omo(f.root(), &["stats", "flags"]).stdout(predicate::str::contains(
        "ws/a lib.rs:load_teams ~ ws/b teams.rs:read_teams",
    ));
}

#[test]
fn a_missing_workspace_is_skipped_with_a_note() {
    let f = Fixture::new();
    f.workspace("a", &["--from", "trunk"]);
    f.workspace("gone", &["--from", "trunk"]);
    std::fs::remove_dir_all(f.wc("gone")).unwrap();
    omo(f.root(), &["dup"])
        .stdout(NONE)
        .stderr(predicate::str::contains("skipped workspace gone"))
        .stderr(predicate::str::contains("in 1 workspace(s)"));
}

#[test]
fn an_unknown_queue_is_refused_and_a_queue_needs_workspaces() {
    let f = Fixture::new();
    let mut cmd = Command::cargo_bin("omo").unwrap();
    cmd.args(["dup", "--queue", "nope", "--repo"]).arg(f.root());
    cmd.assert().failure();
    let mut cmd = Command::cargo_bin("omo").unwrap();
    cmd.args(["dup", "--queue", "trunk", "a.rs"]);
    cmd.assert().failure();
}
