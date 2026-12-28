//! Conflicts are values in the tree, not text that looks like one (ADR-0032).
//!
//! Two promises are checked end to end: text containing conflict markers never
//! counts as a conflict, and a real conflict stays one through every trip a
//! file makes (a working copy, another queue, git) until it is resolved.

use assert_cmd::Command;
use predicates::prelude::*;
use std::path::{Path, PathBuf};
use tempfile::{tempdir, TempDir};

/// Marker text as a fixture, a document and a half-written example hold it.
const FIXTURE_RS: &str = "pub const F: &str = \"\\\n<<<<<<< left\na\n=======\nb\n>>>>>>> right\n\";\n\npub fn f() -> u8 {\n    1\n}\n";
const FIXTURE_MD: &str =
    "Merging\n=======\n\n```\n<<<<<<< left\na\n=======\nb\n>>>>>>> right\n```\n";
const FIXTURE_TXT: &str = "<<<<<<< never closed\n>>>>>>> stray\n";

struct Repo {
    dir: TempDir,
}

impl Repo {
    fn new() -> Self {
        let repo = Self {
            dir: tempdir().unwrap(),
        };
        repo.omo(&["init", repo.root().to_str().unwrap()]).success();
        repo.run(&["queue", "add", "strict-q"]).success();
        repo
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn omo(&self, args: &[&str]) -> assert_cmd::assert::Assert {
        Command::cargo_bin("omo").unwrap().args(args).assert()
    }

    fn run(&self, args: &[&str]) -> assert_cmd::assert::Assert {
        let mut args = args.to_vec();
        let root = self.root().to_str().unwrap().to_owned();
        args.extend(["--repo", &root]);
        self.omo(&args)
    }

    fn wc(&self, name: &str) -> PathBuf {
        self.root().join(format!("wc-{name}"))
    }

    fn read(&self, name: &str, file: &str) -> String {
        std::fs::read_to_string(self.wc(name).join(file)).unwrap()
    }

    fn write(&self, name: &str, file: &str, text: &str) {
        std::fs::write(self.wc(name).join(file), text).unwrap();
    }

    /// A workspace holding `files` and nothing else, submitted as `s-<name>`.
    fn submit(&self, name: &str, files: &[(&str, &str)]) {
        let wc = self.wc(name);
        std::fs::create_dir_all(&wc).unwrap();
        for (file, text) in files {
            self.write(name, file, text);
        }
        self.run(&["workspace", "add", name, wc.to_str().unwrap()])
            .success();
        self.submit_change(name);
    }

    /// A workspace checked out from the landed head of `queue`.
    fn checkout(&self, name: &str, queue: &str) {
        let wc = self.wc(name);
        let from = format!("reconciled/{queue}");
        self.run(&[
            "workspace",
            "add",
            name,
            wc.to_str().unwrap(),
            "--from",
            &from,
        ])
        .success();
    }

    fn submit_change(&self, name: &str) {
        let (sub, change) = (format!("s-{name}"), format!("ws/{name}"));
        self.run(&["submit", &sub, "--title", &sub, &change])
            .success();
    }

    fn land(&self, name: &str, queue: &str) -> assert_cmd::assert::Assert {
        self.run(&["land", &format!("s-{name}"), "--queue", queue])
    }

    /// The conflicts `queue`'s head carries, as `(path, definition)`.
    fn carried(&self, queue: &str) -> Vec<(String, Option<String>)> {
        let out = self
            .run(&["resolve", "list", "--json", "--queue", queue])
            .get_output()
            .stdout
            .clone();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        v["values"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| {
                let text = |k: &str| x[k].as_str().map(str::to_owned);
                (text("path").unwrap(), text("definition"))
            })
            .collect()
    }

    /// Trunk carrying one real conflict in `lib.rs`, beside marker text.
    fn carrying() -> Self {
        let repo = Self::new();
        let lib = |n: u8| format!("pub fn a() -> u8 {{\n    {n}\n}}\n\npub fn b() {{}}\n");
        repo.submit("base", &[("lib.rs", &lib(0)), ("doc.md", FIXTURE_MD)]);
        repo.land("base", "trunk").success();
        repo.submit("one", &[("lib.rs", &lib(1))]);
        repo.submit("two", &[("lib.rs", &lib(2))]);
        repo.land("one", "trunk").success();
        repo.land("two", "trunk").success();
        assert_eq!(repo.carried("trunk"), [a_conflict()]);
        repo
    }
}

fn a_conflict() -> (String, Option<String>) {
    ("lib.rs".to_owned(), Some("a".to_owned()))
}

#[test]
fn a_strict_queue_lands_files_that_contain_marker_text() {
    let repo = Repo::new();
    let files = [
        ("fixture.rs", FIXTURE_RS),
        ("doc.md", FIXTURE_MD),
        ("odd.txt", FIXTURE_TXT),
    ];
    repo.submit("base", &files);
    repo.land("base", "strict-q")
        .success()
        .stderr(predicate::str::contains("carrying 0 conflict value(s)"));

    // Two concurrent edits of one such file merge, with its text intact.
    let edit = |from: &str, to: &str| FIXTURE_RS.replace(from, to);
    repo.submit("one", &[("fixture.rs", &edit("    1", "    10"))]);
    let two = format!("{FIXTURE_RS}\npub fn g() {{}}\n");
    repo.submit("two", &[("fixture.rs", &two)]);
    repo.land("one", "strict-q").success();
    repo.land("two", "strict-q").success();
    assert!(repo.carried("strict-q").is_empty());

    repo.checkout("check", "strict-q");
    let merged = format!("{}\npub fn g() {{}}\n", edit("    1", "    10"));
    assert_eq!(repo.read("check", "fixture.rs"), merged);
    assert_eq!(repo.read("check", "doc.md"), FIXTURE_MD);
    assert_eq!(repo.read("check", "odd.txt"), FIXTURE_TXT);
}

/// This repository's own tests and documents are full of marker text. It must
/// be able to live in a strict queue (13 false conflicts before ADR-0032).
#[test]
fn omoplata_itself_lands_on_a_strict_queue() {
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).unwrap();
            }
        }
    }
    let repo = Repo::new();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for dir in ["crates", "docs", "verus"] {
        copy(&source.join(dir), &repo.wc("self").join(dir));
    }
    repo.submit("self", &[]);
    repo.land("self", "strict-q")
        .success()
        .stderr(predicate::str::contains("carrying 0 conflict value(s)"));
    assert!(repo.carried("strict-q").is_empty());
}

#[test]
fn a_real_conflict_is_refused_by_a_strict_queue_and_carried_by_trunk() {
    let repo = Repo::carrying();
    // Content that carries it is refused, though the queue never saw either
    // side: the conflict arrives with the working copy.
    repo.checkout("w", "trunk");
    repo.submit_change("w");
    repo.land("w", "strict-q")
        .failure()
        .stderr(predicate::str::contains("refuses carried conflict values"));
}

#[test]
fn a_conflict_survives_edits_in_a_working_copy_until_it_is_resolved_there() {
    let repo = Repo::carrying();
    repo.checkout("w", "trunk");
    let text = repo.read("w", "lib.rs");
    assert!(text.contains("<<<<<<< left"), "{text}");
    repo.write(
        "w",
        "lib.rs",
        &text.replace("pub fn b() {}", "pub fn b() { a(); }"),
    );
    repo.submit_change("w");
    repo.land("w", "trunk").success();
    assert_eq!(repo.carried("trunk"), [a_conflict()]);

    repo.checkout("fix", "trunk");
    let resolved = "pub fn a() -> u8 {\n    3\n}\n\npub fn b() { a(); }\n";
    repo.write("fix", "lib.rs", resolved);
    repo.submit_change("fix");
    repo.land("fix", "trunk").success();
    assert!(repo.carried("trunk").is_empty());
    repo.checkout("check", "trunk");
    assert_eq!(repo.read("check", "lib.rs"), resolved);
}

#[test]
fn a_half_resolved_file_cannot_be_submitted_or_landed() {
    let repo = Repo::carrying();
    repo.checkout("w", "trunk");
    repo.submit_change("w");
    let text = repo.read("w", "lib.rs").replace("=======\n", "");
    repo.write("w", "lib.rs", &text);
    for result in [
        repo.land("w", "trunk"),
        repo.run(&["submit", "again", "--title", "again", "ws/w"]),
        repo.run(&["stack", "--workspace", "w"]),
    ] {
        result
            .failure()
            .stderr(predicate::str::contains("lib.rs"))
            .stderr(predicate::str::contains("conflict markers are incomplete"));
    }
    // Discarding it is still possible.
    let switch = ["switch", "reconciled/trunk", "--workspace", "w"];
    repo.run(&[&switch[..], &["--force"]].concat()).success();
}

#[test]
fn a_resolution_may_contain_marker_text_when_asked_to() {
    let repo = Repo::carrying();
    let with = repo.root().join("with.txt");
    std::fs::write(&with, "    // <<<<<<< left\n<<<<<<< left\n    3\n").unwrap();
    let apply = [
        "resolve",
        "apply",
        "lib.rs",
        "--with",
        with.to_str().unwrap(),
    ];
    repo.run(&apply)
        .failure()
        .stderr(predicate::str::contains("allow-markers"));
    repo.run(&[&apply[..], &["--allow-markers"]].concat())
        .success();
    assert!(repo.carried("trunk").is_empty());
    repo.checkout("check", "trunk");
    assert!(repo
        .read("check", "lib.rs")
        .contains("<<<<<<< left\n    3\n"));
}

/// A conflict and a look-alike in one file: the working copy lengthens the real
/// markers, so each is read back as what it is.
#[test]
fn a_conflict_beside_marker_text_in_one_file_stays_distinct() {
    let repo = Repo::new();
    let doc = |line: &str| format!("{FIXTURE_MD}\n{line}\n");
    repo.submit("base", &[("doc.md", &doc("zero"))]);
    repo.land("base", "trunk").success();
    repo.submit("one", &[("doc.md", &doc("one"))]);
    repo.submit("two", &[("doc.md", &doc("two"))]);
    repo.land("one", "trunk").success();
    repo.land("two", "trunk").success();
    assert_eq!(repo.carried("trunk").len(), 1);

    repo.checkout("w", "trunk");
    let text = repo.read("w", "doc.md");
    assert!(text.starts_with(FIXTURE_MD), "{text}");
    assert!(
        text.contains("<<<<<<<< left\none\n========\ntwo\n>>>>>>>> right\n"),
        "{text}"
    );
    repo.write("w", "doc.md", &text.replace("Merging", "Merged"));
    repo.submit_change("w");
    repo.land("w", "trunk").success();
    assert_eq!(repo.carried("trunk").len(), 1);

    repo.run(&["resolve", "apply", "doc.md", "--take", "mine"])
        .success();
    repo.checkout("check", "trunk");
    let want = doc("two").replace("Merging", "Merged");
    assert_eq!(repo.read("check", "doc.md"), want);
}

/// Trunk carries a conflict in `doc.md`, whose title makes its markers longer.
fn carrying_under_a_title() -> Repo {
    let repo = Repo::new();
    let doc = |line: &str| format!("Title\n=======\n\n{line}\n");
    repo.submit("base", &[("doc.md", &doc("zero"))]);
    repo.land("base", "trunk").success();
    repo.submit("one", &[("doc.md", &doc("one"))]);
    repo.submit("two", &[("doc.md", &doc("two"))]);
    repo.land("one", "trunk").success();
    repo.land("two", "trunk").success();
    repo
}

/// `doc.md` without the line that made its markers longer.
fn without_title_rule(text: &str) -> String {
    let edited = text.replace("Title\n=======\n", "Title\n");
    assert!(edited != text && edited.contains("\n========\n"), "{text}");
    edited
}

/// Deleting the text that made the markers longer must not hide the conflict
/// from later snapshots, of which `submit` and `land` each take one.
#[test]
fn a_conflict_survives_deleting_the_text_that_lengthened_its_markers() {
    let repo = carrying_under_a_title();
    repo.checkout("w", "trunk");
    let edited = without_title_rule(&repo.read("w", "doc.md"));
    repo.write("w", "doc.md", &edited);
    for _ in 0..3 {
        repo.submit_change("w");
    }
    repo.land("w", "strict-q")
        .failure()
        .stderr(predicate::str::contains("refuses carried conflict values"));
    repo.land("w", "trunk").success();
    assert_eq!(repo.carried("trunk").len(), 1);
}

#[test]
fn a_conflict_survives_deleting_that_text_in_git() {
    let repo = carrying_under_a_title();
    let gitdir = tempdir().unwrap();
    let g = gitdir.path();
    let gp = g.to_str().unwrap();
    git(g, &["init", "-q", "-b", "main"]);
    repo.run(&["git", "bridge", gp]).success();
    git(g, &["checkout", "-q", "-b", "work", "omo/trunk"]);
    let edited = without_title_rule(&std::fs::read_to_string(g.join("doc.md")).unwrap());
    for n in ["first", "second"] {
        std::fs::write(g.join("doc.md"), edited.replace("Title", n)).unwrap();
        git(g, &["commit", "-qam", n]);
        repo.run(&["git", "import", gp, "--trunk", "work"])
            .success();
        assert_eq!(repo.carried("trunk").len(), 1, "{n}");
    }
}

/// A repository written before conflicts were values: the head is a plain blob
/// of marker text, and only the provenance record says which text is real.
#[test]
fn conflicts_landed_by_an_older_version_are_still_conflicts() {
    let repo = Repo::carrying();
    repo.checkout("old", "trunk");
    let marked = repo.read("old", "lib.rs");
    // Rebuild that state: marker text snapshotted as text, made the head.
    let legacy = Repo::new();
    legacy.submit("seed", &[("lib.rs", &marked), ("doc.md", FIXTURE_MD)]);
    legacy.land("seed", "trunk").success();
    assert!(legacy.carried("trunk").is_empty(), "no record, no conflict");

    let from = repo.root().join(".omoplata/conflicts");
    let to = legacy.root().join(".omoplata/conflicts");
    std::fs::create_dir_all(&to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let path = entry.unwrap().path();
        let record = std::fs::read_to_string(&path).unwrap();
        let mut record: serde_json::Value = serde_json::from_str(&record).unwrap();
        record.as_object_mut().unwrap().remove("in_tree");
        std::fs::write(to.join(path.file_name().unwrap()), record.to_string()).unwrap();
    }
    assert_eq!(legacy.carried("trunk"), [a_conflict()]);
    legacy.checkout("w", "trunk");
    legacy.submit_change("w");
    legacy
        .land("w", "strict-q")
        .failure()
        .stderr(predicate::str::contains("refuses carried conflict values"));
    legacy
        .run(&["resolve", "apply", "lib.rs", "--take", "onto"])
        .success();
    assert!(legacy.carried("trunk").is_empty());
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// Git holds a conflict as marker text. A commit made there on top of it must
/// bring back the conflict it left alone, and the resolution it made.
#[test]
fn a_conflict_survives_a_trip_through_git() {
    let repo = Repo::carrying();
    let gitdir = tempdir().unwrap();
    let g = gitdir.path();
    git(g, &["init", "-q", "-b", "main"]);
    let gp = g.to_str().unwrap();
    repo.run(&["git", "bridge", gp]).success();
    git(g, &["checkout", "-q", "omo/trunk"]);
    let marked = std::fs::read_to_string(g.join("lib.rs")).unwrap();
    assert!(marked.contains("<<<<<<< left"), "{marked}");
    git(g, &["checkout", "-q", "-b", "work"]);

    let import = ["git", "import", gp, "--trunk", "work"];
    std::fs::write(g.join("new.txt"), "from git\n").unwrap();
    git(g, &["add", "."]);
    git(g, &["commit", "-qm", "unrelated"]);
    repo.run(&import).success();
    assert_eq!(repo.carried("trunk"), [a_conflict()]);
    repo.checkout("check", "trunk");
    assert_eq!(repo.read("check", "new.txt"), "from git\n");

    // Diverge: trunk edits one file, git resolves the conflict.
    repo.checkout("w", "trunk");
    repo.write("w", "new.txt", "from omo\n");
    repo.submit_change("w");
    repo.land("w", "trunk").success();
    std::fs::write(
        g.join("lib.rs"),
        "pub fn a() -> u8 {\n    3\n}\n\npub fn b() {}\n",
    )
    .unwrap();
    git(g, &["commit", "-qam", "resolve"]);
    repo.run(&[&import[..], &["--merge"]].concat()).success();
    assert!(repo.carried("trunk").is_empty());
    repo.checkout("merged", "trunk");
    assert_eq!(repo.read("merged", "new.txt"), "from omo\n");
    assert!(repo.read("merged", "lib.rs").contains("    3\n"));
    repo.run(&["git", "bridge", gp]).success();
}

#[cfg(unix)]
#[test]
fn a_conflicted_script_stays_executable_until_and_after_it_is_resolved() {
    use std::os::unix::fs::PermissionsExt as _;
    let executable = |path: &Path| {
        let mode = std::fs::metadata(path).unwrap().permissions().mode();
        mode & 0o100 != 0
    };
    let r = Repo::new();
    let base = r.wc("base");
    std::fs::create_dir_all(&base).unwrap();
    r.write("base", "run.sh", "echo hi\n");
    let mode = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(base.join("run.sh"), mode).unwrap();
    r.submit("base", &[]);
    r.land("base", "trunk").success();
    r.checkout("one", "trunk");
    r.checkout("two", "trunk");
    for (name, text) in [("one", "echo hello\n"), ("two", "echo hey\n")] {
        r.write(name, "run.sh", text);
        r.submit_change(name);
        r.land(name, "trunk").success();
    }
    assert_eq!(r.carried("trunk").len(), 1);
    r.checkout("see", "trunk");
    assert!(executable(&r.wc("see").join("run.sh")));
    assert!(r.read("see", "run.sh").contains("<<<<<<< "));

    r.run(&["resolve", "apply", "run.sh", "--take", "mine"])
        .success();
    r.checkout("after", "trunk");
    assert_eq!(r.read("after", "run.sh"), "echo hey\n");
    assert!(executable(&r.wc("after").join("run.sh")));
}

#[test]
fn two_versions_of_a_new_file_conflict_when_one_starts_with_a_blank_line() {
    // Issue #86: they used to land as both texts, one after the other.
    let repo = Repo::new();
    repo.submit("base", &[("other.txt", "other\n")]);
    repo.land("base", "trunk").success();
    repo.checkout("one", "trunk");
    repo.checkout("two", "trunk");
    repo.write("one", "new.txt", "\nguard\n");
    repo.write("two", "new.txt", "text\nguard\n");
    for name in ["one", "two"] {
        repo.run(&["stack", "--workspace", name]).success();
        repo.submit_change(name);
        repo.land(name, "trunk").success();
    }
    assert_eq!(repo.carried("trunk"), [("new.txt".to_owned(), None)]);
}

#[test]
fn two_sections_added_at_the_end_conflict_when_one_starts_with_a_blank_line() {
    let repo = Repo::new();
    repo.submit("base", &[("doc.md", "# Title\n")]);
    repo.land("base", "trunk").success();
    repo.checkout("one", "trunk");
    repo.checkout("two", "trunk");
    repo.write("one", "doc.md", "# Title\n\nOne\n");
    repo.write("two", "doc.md", "# Title\nTwo\n");
    for name in ["one", "two"] {
        repo.run(&["stack", "--workspace", name]).success();
        repo.submit_change(name);
        repo.land(name, "trunk").success();
    }
    assert_eq!(repo.carried("trunk"), [("doc.md".to_owned(), None)]);
}
