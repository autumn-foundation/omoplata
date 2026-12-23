use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::tempdir;

fn omo() -> Command {
    Command::cargo_bin("omo").unwrap()
}

#[test]
fn version_flag() {
    omo()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains(env!("CARGO_PKG_VERSION")));
}

#[test]
fn help_lists_subcommands() {
    omo()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("init"))
        .stdout(predicate::str::contains("status"));
}

#[test]
fn init_then_status() {
    let dir = tempdir().unwrap();
    omo()
        .arg("init")
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Initialized empty omoplata repository",
        ));
    assert!(dir.path().join(".omoplata").is_dir());
    omo()
        .arg("status")
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("On omoplata repository"));
}

#[test]
fn init_twice_fails() {
    let dir = tempdir().unwrap();
    omo().arg("init").arg(dir.path()).assert().success();
    omo()
        .arg("init")
        .arg(dir.path())
        .assert()
        .failure()
        .stderr(predicate::str::contains("already exists"));
}

#[test]
fn status_uninitialized() {
    let dir = tempdir().unwrap();
    omo()
        .arg("status")
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("not an omoplata repository"));
}

#[test]
fn hash_object_then_cat_object() {
    let dir = tempdir().unwrap();
    omo().arg("init").arg(dir.path()).assert().success();

    let file = dir.path().join("hello.txt");
    std::fs::write(&file, b"hello omoplata\n").unwrap();

    let out = omo()
        .args(["hash", "--repo"])
        .arg(dir.path())
        .arg(&file)
        .output()
        .unwrap();
    assert!(out.status.success());
    let id = String::from_utf8(out.stdout).unwrap();
    let id = id.trim();
    assert!(id.starts_with("sha256:"), "unexpected id: {id}");

    omo()
        .args(["cat", "--repo"])
        .arg(dir.path())
        .arg(id)
        .assert()
        .success()
        .stdout("hello omoplata\n");
}

#[test]
fn cat_object_unknown_fails() {
    let dir = tempdir().unwrap();
    omo().arg("init").arg(dir.path()).assert().success();
    omo()
        .args(["cat", "--repo"])
        .arg(dir.path())
        .arg("sha256:0000000000000000000000000000000000000000000000000000000000000000")
        .assert()
        .failure();
}

#[test]
fn diff_shows_hunk() {
    let dir = tempdir().unwrap();
    let base = dir.path().join("base.txt");
    let target = dir.path().join("target.txt");
    std::fs::write(&base, "a\nb\nc\n").unwrap();
    std::fs::write(&target, "a\nx\nc\n").unwrap();
    omo()
        .arg("diff")
        .arg(&base)
        .arg(&target)
        .assert()
        .success()
        .stdout(predicate::str::contains("@@"))
        .stdout(predicate::str::contains("-b"))
        .stdout(predicate::str::contains("+x"));
}

#[test]
fn merge_clean_disjoint_edits() {
    let dir = tempdir().unwrap();
    let base = dir.path().join("base.txt");
    let left = dir.path().join("left.txt");
    let right = dir.path().join("right.txt");
    std::fs::write(&base, "a\nb\nc\nd\n").unwrap();
    std::fs::write(&left, "A\nb\nc\nd\n").unwrap(); // edits line 1
    std::fs::write(&right, "a\nb\nc\nD\n").unwrap(); // edits line 4
    omo()
        .arg("merge")
        .arg(&base)
        .arg(&left)
        .arg(&right)
        .assert()
        .success()
        .stdout("A\nb\nc\nD\n");
}

#[test]
fn defs_lists_definitions_in_source_order() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("lib.rs");
    std::fs::write(
        &file,
        "struct Point { x: i32 }\nfn free() {}\nmod inner {\n    fn nested() {}\n}\n",
    )
    .unwrap();
    omo()
        .arg("defs")
        .arg(&file)
        .assert()
        .success()
        .stdout(predicate::str::contains("struct Point (lines 1-1)"))
        .stdout(predicate::str::contains("fn free (lines 2-2)"))
        .stdout(predicate::str::contains("mod inner"))
        .stdout(predicate::str::contains("fn inner::nested"));
}

#[test]
fn track_detects_rename() {
    let dir = tempdir().unwrap();
    let old = dir.path().join("old.rs");
    let new = dir.path().join("new.rs");
    std::fs::write(&old, "fn foo() { let x = 41 + 1; }\n").unwrap();
    std::fs::write(&new, "fn bar() { let x = 41 + 1; }\n").unwrap();
    omo()
        .arg("track")
        .arg(&old)
        .arg(&new)
        .assert()
        .success()
        .stdout(predicate::str::contains("renamed foo -> bar (fn)"));
}

#[test]
fn ref_set_list_undo_and_op_log() {
    let dir = tempdir().unwrap();
    omo().arg("init").arg(dir.path()).assert().success();

    let a = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
    let b = "sha256:2222222222222222222222222222222222222222222222222222222222222222";

    // Set two refs.
    omo()
        .args(["ref", "set", "a", a, "--repo"])
        .arg(dir.path())
        .assert()
        .success();
    omo()
        .args(["ref", "set", "b", b, "--repo"])
        .arg(dir.path())
        .assert()
        .success();

    // `ref list` shows both.
    omo()
        .args(["ref", "list", "--repo"])
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains(format!("a {a}")))
        .stdout(predicate::str::contains(format!("b {b}")));

    // `revset 'a | b'` prints the two commit ids.
    omo()
        .args(["revset", "a | b", "--repo"])
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains(a))
        .stdout(predicate::str::contains(b));

    // `op undo` reverts the last op (deletes ref b).
    omo()
        .args(["op", "undo", "--repo"])
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("undo of #1"));

    // `ref list` now shows only a.
    omo()
        .args(["ref", "list", "--repo"])
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains(format!("a {a}")))
        .stdout(predicate::str::contains("b ").not());

    // `op log` shows the growing history (3 entries: two sets + the undo).
    omo()
        .args(["op", "log", "--repo"])
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("#2 undo #1"))
        .stdout(predicate::str::contains("#1 set-ref b"))
        .stdout(predicate::str::contains("#0 set-ref a"));
}

#[test]
fn revset_unknown_ref_fails() {
    let dir = tempdir().unwrap();
    omo().arg("init").arg(dir.path()).assert().success();
    omo()
        .args(["revset", "nope", "--repo"])
        .arg(dir.path())
        .assert()
        .failure()
        .stderr(predicate::str::contains("unknown ref"));
}

#[test]
fn merge_file_rust_two_sided_append_admitted_by_certificate() {
    // Both sides append a new top-level fn at the same location. The two
    // appends land at the same line-level anchor, so the whole-file line kernel
    // has no commutation witness for them; the structural driver's merge
    // certificate (each item a unit, every input byte accounted for) is what
    // the kernel checks and admits (I8/I11).
    let dir = tempdir().unwrap();
    let base = dir.path().join("base.rs");
    let left = dir.path().join("left.rs");
    let right = dir.path().join("right.rs");
    std::fs::write(&base, "fn a() {}\n\nfn b() {}\n").unwrap();
    std::fs::write(&left, "fn a() {}\n\nfn b() {}\n\nfn c() {}\n").unwrap();
    std::fs::write(&right, "fn a() {}\n\nfn b() {}\n\nfn d() {}\n").unwrap();
    omo()
        .arg("merge-file")
        .arg(&base)
        .arg(&left)
        .arg(&right)
        .assert()
        .success()
        .stdout("fn a() {}\n\nfn b() {}\n\nfn c() {}\n\nfn d() {}\n")
        .stderr(predicate::str::contains(
            "rust-structural merge: 0 conflict(s)",
        ))
        .stderr(predicate::str::contains(
            "kernel: admitted (merge certificate",
        ));
}

#[test]
fn merge_file_keeps_one_sided_doc_comment_edit() {
    // Regression: the structural driver used to keep the base's doc comment
    // when the other side edited elsewhere, silently dropping the left edit.
    let dir = tempdir().unwrap();
    let base = dir.path().join("base.rs");
    let left = dir.path().join("left.rs");
    let right = dir.path().join("right.rs");
    std::fs::write(&base, "/// doc\nfn a() {}\n").unwrap();
    std::fs::write(&left, "/// doc CHANGED\nfn a() {}\n").unwrap();
    std::fs::write(&right, "/// doc\nfn a() {}\n\nfn b() {}\n").unwrap();
    omo()
        .arg("merge-file")
        .arg(&base)
        .arg(&left)
        .arg(&right)
        .assert()
        .success()
        .stdout("/// doc CHANGED\nfn a() {}\n\nfn b() {}\n");
}

#[test]
fn merge_file_admits_identical_edits() {
    // Both sides make the same change: the whole-file line kernel has no
    // witness for identical hunks, but the line driver's region certificate
    // admits taking the shared change once.
    let dir = tempdir().unwrap();
    let base = dir.path().join("base.txt");
    let left = dir.path().join("left.txt");
    let right = dir.path().join("right.txt");
    std::fs::write(&base, "a\nb\n").unwrap();
    std::fs::write(&left, "a\nB\n").unwrap();
    std::fs::write(&right, "a\nB\n").unwrap();
    omo()
        .arg("merge-file")
        .arg(&base)
        .arg(&left)
        .arg(&right)
        .assert()
        .success()
        .stdout("a\nB\n")
        .stderr(predicate::str::contains("kernel: admitted"));
}

#[test]
fn merge_file_rust_disjoint_kernel_admitted() {
    // Disjoint edits (each side edits a different definition's body) are
    // disjoint-support at the line level: the structural driver merges cleanly
    // and the trusted kernel independently witnesses the merge, admitting it.
    let dir = tempdir().unwrap();
    let base = dir.path().join("base.rs");
    let left = dir.path().join("left.rs");
    let right = dir.path().join("right.rs");
    std::fs::write(&base, "fn a() {}\n\nfn b() {}\n").unwrap();
    std::fs::write(&left, "fn a() { let x = 1; }\n\nfn b() {}\n").unwrap();
    std::fs::write(&right, "fn a() {}\n\nfn b() { let y = 2; }\n").unwrap();
    omo()
        .arg("merge-file")
        .arg(&base)
        .arg(&left)
        .arg(&right)
        .assert()
        .success()
        .stdout(predicate::str::contains("let x = 1;"))
        .stdout(predicate::str::contains("let y = 2;"))
        .stderr(predicate::str::contains(
            "rust-structural merge: 0 conflict(s)",
        ))
        .stderr(predicate::str::contains("kernel: admitted"));
}

#[test]
fn merge_file_validate_pass_accepts_and_exits_zero() {
    // P9: a clean, kernel-admitted merge is provisional. With a *passing*
    // validator (`true`), dynamic validation confirms it: the merge stands, the
    // merged doc prints to stdout, `dynamic validation PASSED` to stderr, exit 0.
    let dir = tempdir().unwrap();
    let base = dir.path().join("base.txt");
    let left = dir.path().join("left.txt");
    let right = dir.path().join("right.txt");
    std::fs::write(&base, "a\nb\nc\nd\n").unwrap();
    std::fs::write(&left, "A\nb\nc\nd\n").unwrap(); // edits line 1
    std::fs::write(&right, "a\nb\nc\nD\n").unwrap(); // edits line 4
    omo()
        .arg("merge-file")
        .arg(&base)
        .arg(&left)
        .arg(&right)
        .arg("--validate")
        .arg("true")
        .assert()
        .success()
        .stdout("A\nb\nc\nD\n")
        .stderr(predicate::str::contains("kernel: admitted"))
        .stderr(predicate::str::contains("dynamic validation PASSED"));
}

#[test]
fn merge_file_validate_fail_demotes_to_semantic_conflict() {
    // P9/I12: the same clean, kernel-admitted merge, but the validator (`false`)
    // fails. The provisional acceptance is demoted to a Tier-3 semantic conflict
    // rather than accepted — the demoted conflict view prints to stdout, `dynamic
    // validation FAILED: demoted to semantic conflict (...)` to stderr, exit 1.
    let dir = tempdir().unwrap();
    let base = dir.path().join("base.txt");
    let left = dir.path().join("left.txt");
    let right = dir.path().join("right.txt");
    std::fs::write(&base, "a\nb\nc\nd\n").unwrap();
    std::fs::write(&left, "A\nb\nc\nd\n").unwrap();
    std::fs::write(&right, "a\nb\nc\nD\n").unwrap();
    omo()
        .arg("merge-file")
        .arg(&base)
        .arg(&left)
        .arg(&right)
        .arg("--validate")
        .arg("false")
        .assert()
        .failure()
        // The demoted Tier-3 view carries both sides' intent.
        .stdout(predicate::str::contains("<<<<<<< left"))
        .stdout(predicate::str::contains("||||||| base"))
        .stdout(predicate::str::contains(">>>>>>> right"))
        .stderr(predicate::str::contains("kernel: admitted"))
        .stderr(predicate::str::contains(
            "dynamic validation FAILED: demoted to semantic conflict",
        ));
}

#[test]
fn merge_file_validate_not_run_when_merge_conflicts() {
    // P9: there is nothing provisional to validate on a merge that already
    // conflicts, so the validator is never run — even a `false` validator does
    // not add a `dynamic validation` line. The driver conflict is reported and
    // the exit is non-zero.
    let dir = tempdir().unwrap();
    let base = dir.path().join("base.txt");
    let left = dir.path().join("left.txt");
    let right = dir.path().join("right.txt");
    std::fs::write(&base, "a\nb\nc\n").unwrap();
    std::fs::write(&left, "a\nX\nc\n").unwrap(); // both edit line 2 differently
    std::fs::write(&right, "a\nY\nc\n").unwrap();
    omo()
        .arg("merge-file")
        .arg(&base)
        .arg(&left)
        .arg(&right)
        .arg("--validate")
        .arg("false")
        .assert()
        .failure()
        .stdout(predicate::str::contains("<<<<<<< left"))
        .stderr(predicate::str::contains("line merge: 1 conflict(s)"))
        .stderr(predicate::str::contains("dynamic validation").not());
}

#[test]
fn admit_disjoint_edits_exits_zero_with_witness() {
    // `omo admit` runs the trusted kernel directly on three files. Disjoint
    // edits commute, so the kernel admits with a commutation witness (exit 0),
    // printing the merged document with both edits.
    let dir = tempdir().unwrap();
    let base = dir.path().join("base.txt");
    let left = dir.path().join("left.txt");
    let right = dir.path().join("right.txt");
    std::fs::write(&base, "a\nb\nc\nd\n").unwrap();
    std::fs::write(&left, "A\nb\nc\nd\n").unwrap(); // edits line 1
    std::fs::write(&right, "a\nb\nc\nD\n").unwrap(); // edits line 4
    omo()
        .arg("admit")
        .arg(&base)
        .arg(&left)
        .arg(&right)
        .assert()
        .success()
        .stdout("A\nb\nc\nD\n")
        .stderr(predicate::str::contains(
            "admitted: commutation witness (support: 1 hunks p, 1 hunks q)",
        ));
}

#[test]
fn admit_conflicting_edits_exits_nonzero() {
    // Overlapping edits do not commute: the kernel refuses to admit and reports
    // a conflict (exit non-zero) — never a silent merge.
    let dir = tempdir().unwrap();
    let base = dir.path().join("base.txt");
    let left = dir.path().join("left.txt");
    let right = dir.path().join("right.txt");
    std::fs::write(&base, "a\nb\nc\n").unwrap();
    std::fs::write(&left, "a\nX\nc\n").unwrap();
    std::fs::write(&right, "a\nY\nc\n").unwrap();
    omo()
        .arg("admit")
        .arg(&base)
        .arg(&left)
        .arg(&right)
        .assert()
        .failure()
        .stdout(predicate::str::contains("<<<<<<< left"))
        .stderr(predicate::str::contains("conflict: 1 region(s)"));
}

#[test]
fn rebase_over_independent_change_is_clean() {
    // My change (edit line 1) and onto's change (edit line 3) are independent, so
    // the rebase replays cleanly and both edits are present. Exit 0.
    let dir = tempdir().unwrap();
    let base = dir.path().join("base.txt");
    let mine = dir.path().join("mine.txt");
    let onto = dir.path().join("onto.txt");
    std::fs::write(&base, "a\nb\nc\nd\n").unwrap();
    std::fs::write(&mine, "a\nB\nc\nd\n").unwrap(); // I edit line 2
    std::fs::write(&onto, "a\nb\nc\nD\n").unwrap(); // the branch edits line 4
    omo()
        .arg("rebase")
        .arg(&base)
        .arg(&mine)
        .arg(&onto)
        .assert()
        .success()
        .stdout("a\nB\nc\nD\n")
        .stderr(predicate::str::contains("rebase: clean"));
}

#[test]
fn rebase_over_overlapping_change_carries_conflict() {
    // My change and onto's change both edit line 2 differently: the rebase does
    // NOT error — it carries the conflict forward as a value, renders mine/onto
    // markers, and exits non-zero.
    let dir = tempdir().unwrap();
    let base = dir.path().join("base.txt");
    let mine = dir.path().join("mine.txt");
    let onto = dir.path().join("onto.txt");
    std::fs::write(&base, "a\nb\nc\n").unwrap();
    std::fs::write(&mine, "a\nX\nc\n").unwrap();
    std::fs::write(&onto, "a\nY\nc\n").unwrap();
    omo()
        .arg("rebase")
        .arg(&base)
        .arg(&mine)
        .arg(&onto)
        .assert()
        .failure()
        .stdout(predicate::str::contains("<<<<<<< mine"))
        .stdout(predicate::str::contains("======="))
        .stdout(predicate::str::contains(">>>>>>> onto"))
        .stdout(predicate::str::contains("X"))
        .stdout(predicate::str::contains("Y"))
        .stderr(predicate::str::contains("rebase: 1 conflict(s) carried"));
}

#[test]
fn merge_file_txt_line_conflict_exits_nonzero() {
    // A non-.rs path uses the line fallback; a same-line divergent edit
    // conflicts and exits non-zero.
    let dir = tempdir().unwrap();
    let base = dir.path().join("base.txt");
    let left = dir.path().join("left.txt");
    let right = dir.path().join("right.txt");
    std::fs::write(&base, "a\nb\nc\n").unwrap();
    std::fs::write(&left, "a\nX\nc\n").unwrap();
    std::fs::write(&right, "a\nY\nc\n").unwrap();
    omo()
        .arg("merge-file")
        .arg(&base)
        .arg(&left)
        .arg(&right)
        .assert()
        .failure()
        .stdout(predicate::str::contains("<<<<<<< left"))
        .stderr(predicate::str::contains("line merge: 1 conflict(s)"));
}

/// Whether the `mergiraf` binary is available on PATH (the guarded structural
/// CLI test below needs it; it is skipped otherwise).
fn mergiraf_available() -> bool {
    std::process::Command::new("mergiraf")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[test]
fn merge_file_json_structural_via_mergiraf() {
    // Guarded: skip when mergiraf is not installed. `omo merge-file` on a `.json`
    // path routes through `select_driver` to the MergirafDriver. Both sides add a
    // distinct key right after `"alpha"`, which a plain line merge conflicts on
    // (both edit the same anchor line). Mergiraf merges it structurally, so the
    // merged output on stdout carries BOTH new keys.
    //
    // We assert on the merged CONTENT, not the process exit code: Mergiraf adds
    // a comma after `"alpha": 1` that neither side wrote on that line, so the
    // aligned merge certificate cannot explain it and the kernel may downgrade
    // the merge (exit non-zero). That is expected and documented in ADR-0013.
    if !mergiraf_available() {
        eprintln!("skipping merge_file_json_structural_via_mergiraf: mergiraf not on PATH");
        return;
    }
    let dir = tempdir().unwrap();
    let base = dir.path().join("base.json");
    let left = dir.path().join("left.json");
    let right = dir.path().join("right.json");
    std::fs::write(&base, "{\n  \"alpha\": 1\n}\n").unwrap();
    std::fs::write(&left, "{\n  \"alpha\": 1,\n  \"beta\": 2\n}\n").unwrap();
    std::fs::write(&right, "{\n  \"alpha\": 1,\n  \"gamma\": 3\n}\n").unwrap();
    omo()
        .arg("merge-file")
        .arg(&base)
        .arg(&left)
        .arg(&right)
        .assert()
        // Assert on merged content + driver name, not the exit code (see above).
        .stdout(predicate::str::contains("beta"))
        .stdout(predicate::str::contains("gamma"))
        .stderr(predicate::str::contains("mergiraf merge:"));
}

#[test]
fn merge_file_python_two_appends_admitted_via_mergiraf_certificate() {
    // Guarded: skip when mergiraf is not installed. Both sides append a method
    // to one Python class. The whole-file line kernel calls that an overlap;
    // Mergiraf merges it, and the aligned merge certificate (ADR-0013) lets
    // the kernel admit Mergiraf's proposal, so the command exits 0.
    if !mergiraf_available() {
        eprintln!("skipping merge_file_python_two_appends_admitted_via_mergiraf_certificate: mergiraf not on PATH");
        return;
    }
    let dir = tempdir().unwrap();
    let base = dir.path().join("base.py");
    let left = dir.path().join("left.py");
    let right = dir.path().join("right.py");
    let class = "class A:\n    def a(self):\n        return 1\n";
    std::fs::write(&base, class).unwrap();
    std::fs::write(
        &left,
        format!("{class}\n    def b(self):\n        return 2\n"),
    )
    .unwrap();
    std::fs::write(
        &right,
        format!("{class}\n    def c(self):\n        return 3\n"),
    )
    .unwrap();
    omo()
        .arg("merge-file")
        .arg(&base)
        .arg(&left)
        .arg(&right)
        .assert()
        .success()
        .stdout(predicate::str::contains("def b(self)"))
        .stdout(predicate::str::contains("def c(self)"))
        .stderr(predicate::str::contains("mergiraf merge:"))
        .stderr(predicate::str::contains(
            "kernel: admitted (merge certificate",
        ));
}

#[test]
fn merge_conflict_exits_nonzero_with_markers() {
    let dir = tempdir().unwrap();
    let base = dir.path().join("base.txt");
    let left = dir.path().join("left.txt");
    let right = dir.path().join("right.txt");
    std::fs::write(&base, "a\nb\nc\n").unwrap();
    std::fs::write(&left, "a\nX\nc\n").unwrap();
    std::fs::write(&right, "a\nY\nc\n").unwrap();
    omo()
        .arg("merge")
        .arg(&base)
        .arg(&left)
        .arg(&right)
        .assert()
        .failure()
        .stdout(predicate::str::contains("<<<<<<< left"))
        .stdout(predicate::str::contains("======="))
        .stdout(predicate::str::contains(">>>>>>> right"))
        .stderr(predicate::str::contains("1 conflict(s)"));
}

/// Whether `git` is available on PATH (the git-interop CLI tests need it).
fn git_available() -> bool {
    std::process::Command::new("git")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn run_git(dir: &std::path::Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .expect("spawn git");
    assert!(status.success(), "git {args:?} failed");
}

#[test]
fn git_verify_and_import_against_real_repo() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping git verify/import CLI test");
        return;
    }
    // Build a real git repo.
    let work = tempdir().unwrap();
    let root = work.path();
    run_git(root, &["init", "-q"]);
    std::fs::write(root.join("f.txt"), b"content\n").unwrap();
    run_git(root, &["add", "f.txt"]);
    run_git(
        root,
        &[
            "-c",
            "user.email=test@omoplata.dev",
            "-c",
            "user.name=Omoplata Test",
            "commit",
            "-q",
            "-m",
            "initial",
        ],
    );
    let git_dir = root.join(".git");

    // `omo git verify` exits 0 and reports PASS.
    omo()
        .arg("git")
        .arg("verify")
        .arg(&git_dir)
        .assert()
        .success()
        .stdout(predicate::str::contains("round-trip gate: PASS"))
        .stdout(predicate::str::contains("blobs:"));

    // `omo git import` into a fresh omoplata repo reports >=1 blob.
    let omo_dir = tempdir().unwrap();
    omo().arg("init").arg(omo_dir.path()).assert().success();
    omo()
        .arg("git")
        .arg("import")
        .arg(&git_dir)
        .arg("--repo")
        .arg(omo_dir.path())
        .assert()
        .success()
        .stdout(predicate::str::is_match(r"imported blobs:\s+[1-9]").unwrap())
        .stdout(predicate::str::contains("git -> omoplata mappings:"));
}

/// Regression: `omo git verify <worktree-root>` (the natural wrong invocation,
/// pointing at the repo root rather than its `.git`) must auto-descend and
/// PASS with real non-zero counts — not report `total: 0` + PASS.
#[test]
fn git_verify_against_worktree_root_autodescends() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping worktree-root verify CLI test");
        return;
    }
    let work = tempdir().unwrap();
    let root = work.path();
    run_git(root, &["init", "-q"]);
    std::fs::write(root.join("f.txt"), b"content\n").unwrap();
    run_git(root, &["add", "f.txt"]);
    git_commit(root, "initial");

    // Point at the ROOT, not `<root>/.git`.
    omo()
        .arg("git")
        .arg("verify")
        .arg(root)
        .assert()
        .success()
        .stdout(predicate::str::contains("round-trip gate: PASS"))
        // Real, non-zero counts (the old bug printed `total:   0`).
        .stdout(predicate::str::is_match(r"total:\s+[1-9]").unwrap())
        .stdout(predicate::str::is_match(r"blobs:\s+[1-9]").unwrap());
}

/// Regression: `omo git verify <empty-dir>` must NOT PASS — it exits non-zero
/// and its output never contains `PASS`. A false "found nothing → PASS" gate
/// is a silent wrong answer.
#[test]
fn git_verify_against_empty_dir_is_not_pass() {
    let empty = tempdir().unwrap();
    let assert = omo()
        .arg("git")
        .arg("verify")
        .arg(empty.path())
        .assert()
        .failure();
    // Neither stdout nor stderr may contain "PASS".
    let out = assert.get_output();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !combined.contains("PASS"),
        "verify of an empty dir must never say PASS; got:\n{combined}"
    );
    assert!(
        combined.contains("not a git repository"),
        "expected a clear not-a-repository error; got:\n{combined}"
    );
}

/// Regression: `omo git import <empty-dir>` errors (non-zero exit) and imports
/// nothing, rather than succeeding with `refs walked: 0`.
#[test]
fn git_import_against_empty_dir_errors() {
    let empty = tempdir().unwrap();
    let omo_dir = tempdir().unwrap();
    omo().arg("init").arg(omo_dir.path()).assert().success();
    omo()
        .arg("git")
        .arg("import")
        .arg(empty.path())
        .arg("--repo")
        .arg(omo_dir.path())
        .assert()
        .failure()
        .stderr(predicate::str::contains("not a git repository"));
}

fn git_commit(dir: &std::path::Path, message: &str) {
    run_git(
        dir,
        &[
            "-c",
            "user.email=test@omoplata.dev",
            "-c",
            "user.name=Omoplata Test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            message,
        ],
    );
}

#[test]
fn git_log_and_export_against_two_commit_repo() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping git log/export CLI test");
        return;
    }
    // A 2-commit, 2-file repo (a parent edge and a subtree).
    let work = tempdir().unwrap();
    let root = work.path();
    run_git(root, &["init", "-q"]);
    std::fs::write(root.join("a.txt"), b"first\n").unwrap();
    std::fs::create_dir(root.join("sub")).unwrap();
    std::fs::write(root.join("sub").join("b.txt"), b"nested\n").unwrap();
    run_git(root, &["add", "-A"]);
    git_commit(root, "first commit");
    std::fs::write(root.join("a.txt"), b"first\nsecond\n").unwrap();
    run_git(root, &["add", "-A"]);
    git_commit(root, "second commit");
    let git_dir = root.join(".git");

    // `omo git log` lists 2 commits, newest-first, with the parent edge shown.
    let out = omo().arg("git").arg("log").arg(&git_dir).output().unwrap();
    assert!(out.status.success());
    let log = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 2, "expected 2 commits in log, got: {log:?}");
    assert!(lines[0].contains("second commit"), "newest first: {log:?}");
    assert!(lines[1].contains("first commit"), "root last: {log:?}");
    // The newest commit lists a parent; the root's parents are "-".
    assert!(
        lines[0].contains("(parents: "),
        "child must show a parent: {log:?}"
    );
    assert!(
        lines[1].contains("(parents: -)"),
        "root must have no parents: {log:?}"
    );

    // `omo git export` prints PASS and exits 0.
    let out_dir = tempdir().unwrap();
    omo()
        .arg("git")
        .arg("export")
        .arg(&git_dir)
        .arg(out_dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("round-trip vs source: PASS"))
        .stdout(predicate::str::is_match(r"exported \d+ objects").unwrap());
}

#[test]
fn git_verify_and_import_against_gc_packed_repo() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping git verify/import CLI test on a packed repo");
        return;
    }
    // A repo with several commits touching the same file, then `git repack -ad`
    // to force everything into a packfile and drop the loose objects.
    let work = tempdir().unwrap();
    let root = work.path();
    run_git(root, &["init", "-q"]);
    for rev in 0..4 {
        let body: String = (0..80)
            .map(|i| {
                if i < rev * 10 {
                    format!("line {i}: revised at {rev}\n")
                } else {
                    format!("line {i}: original\n")
                }
            })
            .collect();
        std::fs::write(root.join("big.txt"), body).unwrap();
        run_git(root, &["add", "-A"]);
        git_commit(root, &format!("commit {rev}"));
    }
    run_git(root, &["repack", "-adq"]);
    let git_dir = root.join(".git");

    // A packfile must now exist.
    let packs: Vec<_> = std::fs::read_dir(git_dir.join("objects").join("pack"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|x| x == "pack"))
        .collect();
    assert!(!packs.is_empty(), "repack must produce a .pack file");

    // `omo git verify` decodes the pack, PASSes, and reports non-zero counts.
    omo()
        .arg("git")
        .arg("verify")
        .arg(&git_dir)
        .assert()
        .success()
        .stdout(predicate::str::contains("round-trip gate: PASS"))
        .stdout(predicate::str::is_match(r"commits:\s+[1-9]").unwrap())
        .stdout(predicate::str::contains("packfile(s) decoded"));

    // `omo git import` imports objects reconstructed from the pack.
    let omo_dir = tempdir().unwrap();
    omo().arg("init").arg(omo_dir.path()).assert().success();
    omo()
        .arg("git")
        .arg("import")
        .arg(&git_dir)
        .arg("--repo")
        .arg(omo_dir.path())
        .assert()
        .success()
        .stdout(predicate::str::is_match(r"imported commits:\s+[1-9]").unwrap())
        .stdout(predicate::str::is_match(r"imported blobs:\s+[1-9]").unwrap());
}

/// Two files whose first function is essentially the same under a different
/// name, plus an unrelated function in each — the fixtures for `dup`/`similar`.
const FILE_A: &str = "fn area_of_rect(width: f64, height: f64) -> f64 {\n    let area = width * height;\n    area\n}\n\nfn greet(name: &str) -> String {\n    format!(\"hello, {name}!\")\n}\n";
const FILE_B: &str = "fn rectangle_area(width: f64, height: f64) -> f64 {\n    let area = width * height;\n    area\n}\n\nfn factorial(n: u64) -> u64 {\n    let mut acc = 1;\n    for k in 2..=n {\n        acc *= k;\n    }\n    acc\n}\n";

#[test]
fn dup_flags_the_near_identical_pair() {
    let dir = tempdir().unwrap();
    let a = dir.path().join("a.rs");
    let b = dir.path().join("b.rs");
    std::fs::write(&a, FILE_A).unwrap();
    std::fs::write(&b, FILE_B).unwrap();

    // The two rectangle-area functions are flagged as a cross-file duplicate;
    // the unrelated greet/factorial are not.
    omo()
        .arg("dup")
        .arg(&a)
        .arg(&b)
        .assert()
        .success()
        .stdout(predicate::str::contains("area_of_rect"))
        .stdout(predicate::str::contains("rectangle_area"))
        .stdout(predicate::str::contains(" ~ "))
        .stdout(predicate::str::contains("factorial").not());
}

#[test]
fn dup_reports_none_when_all_distinct() {
    let dir = tempdir().unwrap();
    let a = dir.path().join("only.rs");
    std::fs::write(
        &a,
        "fn greet(name: &str) -> String {\n    format!(\"hi {name}\")\n}\n",
    )
    .unwrap();
    omo()
        .arg("dup")
        .arg(&a)
        .assert()
        .success()
        .stdout(predicate::str::contains("no likely duplicate definitions"));
}

#[test]
fn similar_ranks_the_rectangle_function_first() {
    let dir = tempdir().unwrap();
    let a = dir.path().join("a.rs");
    let b = dir.path().join("b.rs");
    std::fs::write(&a, FILE_A).unwrap();
    std::fs::write(&b, FILE_B).unwrap();

    // The top hit for a rectangle-area query is one of the area functions.
    let out = omo()
        .arg("similar")
        .arg("compute area of rectangle")
        .arg(&a)
        .arg(&b)
        .assert()
        .success();
    let stdout = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    let first = stdout.lines().next().unwrap_or("");
    assert!(
        first.contains("area_of_rect") || first.contains("rectangle_area"),
        "expected an area function ranked first, got: {first:?}"
    );
}

#[test]
fn autorebase_clean_records_rebase_op() {
    // R4 end to end: mine and onto edit disjoint regions, so the autorebase is
    // clean (exit 0), both edits are present, the op log gains a Rebase entry with
    // a supersession (new tip), and `omo op log` shows it afterward.
    let dir = tempdir().unwrap();
    omo().arg("init").arg(dir.path()).assert().success();

    let base = dir.path().join("base.txt");
    let mine = dir.path().join("mine.txt");
    let onto = dir.path().join("onto.txt");
    std::fs::write(&base, "a\nb\nc\nd\n").unwrap();
    std::fs::write(&mine, "a\nB\nc\nd\n").unwrap(); // I edit line 2
    std::fs::write(&onto, "a\nb\nc\nD\n").unwrap(); // base advanced line 4

    omo()
        .args(["autorebase"])
        .arg(&base)
        .arg(&mine)
        .arg(&onto)
        .args(["--repo"])
        .arg(dir.path())
        .assert()
        .success()
        .stdout("a\nB\nc\nD\n") // both edits present
        .stderr(predicate::str::contains("autorebase: clean"))
        .stderr(predicate::str::contains("autorebase: new tip"))
        .stderr(predicate::str::contains("op-log: "));

    // The persisted op log now shows the Rebase entry (transaction time).
    omo()
        .args(["op", "log", "--repo"])
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("rebase change"))
        .stdout(predicate::str::contains("(clean)"));
}

#[test]
fn autorebase_conflict_exits_nonzero_with_markers() {
    // mine and onto edit the same line differently: the conflict is carried as a
    // value (markers in the output), the op log still records the Rebase, and the
    // command exits non-zero.
    let dir = tempdir().unwrap();
    omo().arg("init").arg(dir.path()).assert().success();

    let base = dir.path().join("base.txt");
    let mine = dir.path().join("mine.txt");
    let onto = dir.path().join("onto.txt");
    std::fs::write(&base, "a\nb\nc\n").unwrap();
    std::fs::write(&mine, "a\nX\nc\n").unwrap();
    std::fs::write(&onto, "a\nY\nc\n").unwrap();

    omo()
        .args(["autorebase"])
        .arg(&base)
        .arg(&mine)
        .arg(&onto)
        .args(["--repo"])
        .arg(dir.path())
        .assert()
        .failure()
        .stdout(predicate::str::contains("<<<<<<< mine"))
        .stdout(predicate::str::contains(">>>>>>> onto"))
        .stderr(predicate::str::contains("conflict(s) carried"));

    // The Rebase entry is still recorded, marked with its conflict count.
    omo()
        .args(["op", "log", "--repo"])
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("rebase change"))
        .stdout(predicate::str::contains("1 conflict(s)"));
}

#[test]
fn autorebase_requires_initialized_repo() {
    let dir = tempdir().unwrap();
    let base = dir.path().join("base.txt");
    let mine = dir.path().join("mine.txt");
    let onto = dir.path().join("onto.txt");
    std::fs::write(&base, "a\n").unwrap();
    std::fs::write(&mine, "b\n").unwrap();
    std::fs::write(&onto, "a\n").unwrap();
    omo()
        .args(["autorebase"])
        .arg(&base)
        .arg(&mine)
        .arg(&onto)
        .args(["--repo"])
        .arg(dir.path())
        .assert()
        .failure()
        .stderr(predicate::str::contains("no omoplata repository"));
}

#[test]
fn git_fetch_clones_over_the_wire() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping git fetch CLI test");
        return;
    }
    // A 2-commit, 2-file source repo.
    let work = tempdir().unwrap();
    let root = work.path();
    run_git(root, &["init", "-q", "-b", "main"]);
    std::fs::write(root.join("a.txt"), b"first\n").unwrap();
    std::fs::create_dir(root.join("sub")).unwrap();
    std::fs::write(root.join("sub").join("b.txt"), b"nested\n").unwrap();
    run_git(root, &["add", "-A"]);
    git_commit(root, "first commit");
    std::fs::write(root.join("a.txt"), b"first\nsecond\n").unwrap();
    run_git(root, &["add", "-A"]);
    git_commit(root, "second commit");

    // `omo git fetch <source> --repo <dest>` clones over the wire: advertises the
    // ref, receives a packfile, and imports >=1 commit.
    let omo_dir = tempdir().unwrap();
    omo().arg("init").arg(omo_dir.path()).assert().success();
    omo()
        .arg("git")
        .arg("fetch")
        .arg(root)
        .arg("--repo")
        .arg(omo_dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("refs/heads/main"))
        .stdout(predicate::str::contains("HEAD"))
        .stdout(predicate::str::is_match(r"packfile bytes received:\s+[1-9]").unwrap())
        .stdout(predicate::str::is_match(r"imported commits:\s+2").unwrap())
        .stdout(predicate::str::contains("git -> omoplata mappings:"));
}

#[test]
fn stack_submit_land_e2e_cli_test() {
    let dir = tempdir().unwrap();
    let root = dir.path();

    omo().arg("init").arg(root).assert().success();

    // Register a workspace.
    let wc = root.join("wc");
    std::fs::create_dir_all(&wc).unwrap();
    std::fs::write(wc.join("file.txt"), "hello omoplata\n").unwrap();

    omo()
        .args(["workspace", "add", "w1", wc.to_str().unwrap(), "--repo"])
        .arg(root)
        .assert()
        .success();

    // `omo stack` auto-snapshots working copy and prints workspace/stack info.
    omo()
        .args(["stack", "--workspace", "w1", "--repo"])
        .arg(root)
        .assert()
        .success()
        .stdout(predicate::str::contains("workspace: w1"))
        .stdout(predicate::str::contains("stack changes: [ws/w1]"));

    // `omo submit` creates a submission.
    omo()
        .args([
            "submit",
            "sub-1",
            "--title",
            "Initial feature",
            "ws/w1",
            "--repo",
        ])
        .arg(root)
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "submitted sub-1 \"Initial feature\"",
        ));

    // `omo land` lands the submission through the merge queue.
    omo()
        .args(["land", "sub-1", "--repo"])
        .arg(root)
        .assert()
        .success()
        .stdout(predicate::str::contains("landed submission sub-1"));
}

/// `absorb` and `reorder` need multi-change stacks, which do not exist yet.
/// Until they do, both must refuse and leave the repository alone, including
/// not snapshotting the dirty working copy.
#[test]
fn absorb_and_reorder_refuse_without_touching_the_repo() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();
    let wc = root.join("wc");
    std::fs::create_dir_all(&wc).unwrap();
    std::fs::write(wc.join("file.txt"), "one\n").unwrap();
    omo()
        .args(["workspace", "add", "w1", wc.to_str().unwrap(), "--repo"])
        .arg(root)
        .assert()
        .success();
    omo()
        .args(["stack", "--workspace", "w1", "--repo"])
        .arg(root)
        .assert()
        .success();
    std::fs::write(wc.join("file.txt"), "two\n").unwrap();

    let oplog = root.join(".omoplata").join("oplog.jsonl");
    let before = std::fs::read(&oplog).unwrap();

    // `ws/w1` is a real change and `no-such-change` is not; index 0 is the
    // workspace's only change and 7 is out of range. None may report success.
    for (command, arg) in [
        ("absorb", "ws/w1"),
        ("absorb", "no-such-change"),
        ("reorder", "0"),
        ("reorder", "7"),
    ] {
        omo()
            .args([command, arg, "--workspace", "w1", "--repo"])
            .arg(root)
            .assert()
            .code(2)
            .stdout(predicate::str::is_empty())
            .stderr(predicate::str::contains(format!(
                "`omo {command}` is not implemented yet"
            )))
            .stderr(predicate::str::contains("nothing was changed"));
        assert_eq!(std::fs::read(&oplog).unwrap(), before, "{command} {arg}");
        assert_eq!(
            std::fs::read_to_string(wc.join("file.txt")).unwrap(),
            "two\n"
        );
    }
}

#[test]
fn help_marks_absorb_and_reorder_as_not_implemented() {
    omo()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::is_match(r"(?m)^\s+absorb\s+Not implemented yet").unwrap())
        .stdout(predicate::str::is_match(r"(?m)^\s+reorder\s+Not implemented yet").unwrap());
}

#[test]
fn dup_scans_live_workspaces_across_agents() {
    let repo_dir = tempfile::tempdir().unwrap();
    let root = repo_dir.path();
    omo().arg("init").arg(root).assert().success();

    let ws1_dir = tempfile::tempdir().unwrap();
    let ws2_dir = tempfile::tempdir().unwrap();

    let code1 = "fn calculate_total(items: &[i32]) -> i32 {\n    let mut sum = 0;\n    for x in items { sum += x; }\n    sum\n}\n";
    let code2 = "fn calculate_total(items: &[i32]) -> i32 {\n    let mut sum = 0;\n    for x in items { sum += x; }\n    sum\n}\n";

    std::fs::write(ws1_dir.path().join("calc_a.rs"), code1).unwrap();
    std::fs::write(ws2_dir.path().join("calc_b.rs"), code2).unwrap();

    omo()
        .args([
            "workspace",
            "add",
            "agent_a",
            &ws1_dir.path().to_string_lossy(),
            "--repo",
        ])
        .arg(root)
        .assert()
        .success();

    omo()
        .args([
            "workspace",
            "add",
            "agent_b",
            &ws2_dir.path().to_string_lossy(),
            "--repo",
        ])
        .arg(root)
        .assert()
        .success();

    omo()
        .args(["dup", "--repo"])
        .arg(root)
        .assert()
        .success()
        .stdout(predicate::str::contains("workspace agent_a"))
        .stdout(predicate::str::contains("workspace agent_b"));
}

// --- Backport certificates (ADR-0009, I5) ------------------------------------

const FOO: &str = "fn foo() -> i32 {\n    1\n}\n";
const BAR: &str = "fn bar() -> i32 {\n    2\n}\n";
const BAZ: &str = "fn baz() -> i32 {\n    3\n}\n";

/// Register a workspace `name` over a fresh dir holding `shared.rs = content`,
/// snapshot it, submit it (auto-approved) as `sub`, and land it on trunk.
fn land_change(root: &std::path::Path, name: &str, content: &str, sub: &str) {
    let wc = root.join(format!("wc-{name}"));
    std::fs::create_dir_all(&wc).unwrap();
    std::fs::write(wc.join("shared.rs"), content).unwrap();
    omo()
        .args(["workspace", "add", name, wc.to_str().unwrap(), "--repo"])
        .arg(root)
        .assert()
        .success();
    omo()
        .args(["stack", "--workspace", name, "--repo"])
        .arg(root)
        .assert()
        .success();
    omo()
        .args([
            "submit",
            sub,
            "--title",
            sub,
            &format!("ws/{name}"),
            "--repo",
        ])
        .arg(root)
        .assert()
        .success();
    omo()
        .args(["land", sub, "--repo"])
        .arg(root)
        .assert()
        .success();
}

/// Re-snapshot workspace `name`'s file to `content` without re-landing — the
/// change's tip moves while its landed tip stays put ("moved since it landed").
fn move_change(root: &std::path::Path, name: &str, content: &str) {
    std::fs::write(root.join(format!("wc-{name}")).join("shared.rs"), content).unwrap();
    omo()
        .args(["stack", "--workspace", name, "--repo"])
        .arg(root)
        .assert()
        .success();
}

#[test]
fn backport_identity_certificate_when_unchanged() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();
    land_change(root, "a", FOO, "sub-a");
    omo()
        .args(["queue", "add", "release-1", "--repo"])
        .arg(root)
        .assert()
        .success();
    // Unmoved: byte-identical to the reviewed tip → identity certificate.
    omo()
        .args(["backport", "sub-a", "--to", "release-1", "--repo"])
        .arg(root)
        .assert()
        .success()
        .stdout(predicate::str::contains("backported sub-a"))
        .stdout(predicate::str::contains("1 identity, 0 commutation"))
        .stderr(predicate::str::contains("identity"));
}

#[test]
fn backport_commutation_certificate_carries_moved_but_disjoint() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();

    // A authors `foo` and lands; B lands `foo`+`bar` (a disjoint definition).
    land_change(root, "a", FOO, "sub-a");
    land_change(root, "b", &format!("{FOO}{BAR}"), "sub-b");

    omo()
        .args(["queue", "add", "release-1", "--repo"])
        .arg(root)
        .assert()
        .success();

    // A rebases past B: its file gains `bar`, which already landed on trunk.
    // The reviewed definition (`foo`) is untouched, so the approval commutes.
    move_change(root, "a", &format!("{FOO}{BAR}"));

    omo()
        .args(["backport", "sub-a", "--to", "release-1", "--repo"])
        .arg(root)
        .assert()
        .success()
        .stdout(predicate::str::contains("backported sub-a"))
        .stdout(predicate::str::contains("0 identity, 1 commutation"))
        .stderr(predicate::str::contains(
            "commutation (Tier-0 disjoint support",
        ))
        .stderr(predicate::str::contains("fn bar"));
}

#[test]
fn backport_refuses_moved_novel_definition() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();

    land_change(root, "a", FOO, "sub-a");
    land_change(root, "b", &format!("{FOO}{BAR}"), "sub-b");

    omo()
        .args(["queue", "add", "release-1", "--repo"])
        .arg(root)
        .assert()
        .success();

    // A's move introduces `baz` — a definition that never landed anywhere, so
    // it was never reviewed. The carry cannot be witnessed; backport refuses.
    move_change(root, "a", &format!("{FOO}{BAZ}"));

    omo()
        .args(["backport", "sub-a", "--to", "release-1", "--repo"])
        .arg(root)
        .assert()
        .failure()
        .stderr(predicate::str::contains("disturbed definition(s)"))
        .stderr(predicate::str::contains("fn baz"));
}

// --- omo switch (§5.9) -------------------------------------------------------

/// Register two workspaces over their own dirs and return the repo root path.
fn two_workspaces(root: &std::path::Path) {
    omo().arg("init").arg(root).assert().success();
    for name in ["agent-1", "agent-2"] {
        let wc = root.join(format!("wc-{name}"));
        std::fs::create_dir_all(&wc).unwrap();
        omo()
            .args(["workspace", "add", name, wc.to_str().unwrap(), "--repo"])
            .arg(root)
            .assert()
            .success();
    }
}

#[test]
fn switch_moves_workspace_to_another_change_and_materializes_its_tip() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    two_workspaces(root);

    // agent-2 does some work and snapshots it onto its change.
    std::fs::write(root.join("wc-agent-2").join("lib.rs"), FOO).unwrap();
    omo()
        .args(["stack", "--workspace", "agent-2", "--repo"])
        .arg(root)
        .assert()
        .success();

    // One line: agent-1 switches to agent-2's work.
    omo()
        .args(["switch", "ws/agent-2", "--workspace", "agent-1", "--repo"])
        .arg(root)
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "switched workspace agent-1 to change ws/agent-2",
        ));

    // agent-1's working copy now holds agent-2's content...
    assert_eq!(
        std::fs::read_to_string(root.join("wc-agent-1").join("lib.rs")).unwrap(),
        FOO
    );
    // ...and its current change pointer tracks ws/agent-2.
    omo()
        .args(["stack", "--workspace", "agent-1", "--repo"])
        .arg(root)
        .assert()
        .success()
        .stdout(predicate::str::contains("change: ws/agent-2"));
}

#[test]
fn switch_refuses_dirty_working_copy_unless_forced() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    two_workspaces(root);
    std::fs::write(root.join("wc-agent-2").join("lib.rs"), FOO).unwrap();
    omo()
        .args(["stack", "--workspace", "agent-2", "--repo"])
        .arg(root)
        .assert()
        .success();

    // Un-snapshotted edit in agent-1's working copy.
    std::fs::write(root.join("wc-agent-1").join("scratch.txt"), "wip\n").unwrap();

    // A plain switch would clobber it, so it refuses.
    omo()
        .args(["switch", "ws/agent-2", "--workspace", "agent-1", "--repo"])
        .arg(root)
        .assert()
        .failure()
        .stderr(predicate::str::contains("uncommitted edits"));

    // --force discards the edit and switches.
    omo()
        .args([
            "switch",
            "ws/agent-2",
            "--workspace",
            "agent-1",
            "--force",
            "--repo",
        ])
        .arg(root)
        .assert()
        .success();
    assert!(!root.join("wc-agent-1").join("scratch.txt").exists());
    assert_eq!(
        std::fs::read_to_string(root.join("wc-agent-1").join("lib.rs")).unwrap(),
        FOO
    );
}

#[test]
fn switch_unknown_target_fails() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    two_workspaces(root);
    omo()
        .args(["switch", "ws/nobody", "--workspace", "agent-1", "--repo"])
        .arg(root)
        .assert()
        .failure()
        .stderr(predicate::str::contains("cannot switch to"));
}

// --- Distributed: remotes + fetch (ADR-0010, Phase 1) ------------------------

#[test]
fn fetch_replicates_landed_state_and_switch_lands_on_it() {
    // dev-a: the "remote" — a developer lands a change on its own trunk.
    let dir_a = tempdir().unwrap();
    let a = dir_a.path();
    omo().arg("init").arg(a).assert().success();
    land_change(a, "alice", FOO, "sub-alice");

    // dev-b: a second developer on a separate repo wants alice's work.
    let dir_b = tempdir().unwrap();
    let b = dir_b.path();
    omo().arg("init").arg(b).assert().success();
    let bob_wc = b.join("wc-bob");
    std::fs::create_dir_all(&bob_wc).unwrap();
    omo()
        .args([
            "workspace",
            "add",
            "bob",
            bob_wc.to_str().unwrap(),
            "--repo",
        ])
        .arg(b)
        .assert()
        .success();

    // Register dev-a as a remote (its path is the transport) and fetch.
    omo()
        .args(["remote", "add", "origin", a.to_str().unwrap(), "--repo"])
        .arg(b)
        .assert()
        .success();
    omo()
        .args(["fetch", "origin", "--repo"])
        .arg(b)
        .assert()
        .success()
        .stdout(predicate::str::contains("into remotes/origin/*"));

    // The remote-tracking ref now exists locally.
    omo()
        .args(["ref", "list", "--repo"])
        .arg(b)
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "remotes/origin/public/trunk/ws/alice",
        ));

    // bob switches onto alice's remote-landed change via the shorthand.
    omo()
        .args(["switch", "origin/alice", "--workspace", "bob", "--repo"])
        .arg(b)
        .assert()
        .success()
        .stdout(predicate::str::contains("to change ws/alice"));

    // bob's working copy holds alice's content, and his workspace tracks it.
    assert_eq!(
        std::fs::read_to_string(bob_wc.join("shared.rs")).unwrap(),
        FOO
    );
    omo()
        .args(["stack", "--workspace", "bob", "--repo"])
        .arg(b)
        .assert()
        .success()
        .stdout(predicate::str::contains("change: ws/alice"));

    // A re-fetch is idempotent — content-addressed, so nothing new is copied.
    omo()
        .args(["fetch", "origin", "--repo"])
        .arg(b)
        .assert()
        .success()
        .stdout(predicate::str::contains("0 object(s)"));
}

#[test]
fn fetch_unknown_remote_fails() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();
    omo()
        .args(["fetch", "nope", "--repo"])
        .arg(root)
        .assert()
        .failure()
        .stderr(predicate::str::contains("cannot open remote"));
}

#[test]
fn remote_add_list_remove_roundtrip() {
    let dir_a = tempdir().unwrap();
    let a = dir_a.path();
    omo().arg("init").arg(a).assert().success();
    let dir_b = tempdir().unwrap();
    let b = dir_b.path();
    omo().arg("init").arg(b).assert().success();

    omo()
        .args(["remote", "add", "origin", a.to_str().unwrap(), "--repo"])
        .arg(b)
        .assert()
        .success();
    omo()
        .args(["remote", "list", "--repo"])
        .arg(b)
        .assert()
        .success()
        .stdout(predicate::str::contains("origin"));
    omo()
        .args(["remote", "remove", "origin", "--repo"])
        .arg(b)
        .assert()
        .success();
    omo()
        .args(["remote", "list", "--repo"])
        .arg(b)
        .assert()
        .success()
        .stdout(predicate::str::contains("(no remotes registered)"));
}

// --- Distributed Phase 2: push to a remote landing authority (ADR-0010) ------

/// Register workspace `name` in repo `root`, write `content`, snapshot, and
/// submit as `sub`. `pending` leaves it awaiting approval instead of
/// auto-approving. Does *not* land — the submission is left ready to push.
fn prepare_submission(root: &std::path::Path, name: &str, content: &str, sub: &str, pending: bool) {
    let wc = root.join(format!("wc-{name}"));
    std::fs::create_dir_all(&wc).unwrap();
    std::fs::write(wc.join("lib.rs"), content).unwrap();
    omo()
        .args(["workspace", "add", name, wc.to_str().unwrap(), "--repo"])
        .arg(root)
        .assert()
        .success();
    omo()
        .args(["stack", "--workspace", name, "--repo"])
        .arg(root)
        .assert()
        .success();
    let mut args = vec!["submit", sub, "--title", sub];
    if pending {
        args.push("--pending");
    }
    let change = format!("ws/{name}");
    args.push(&change);
    args.push("--repo");
    omo().args(args).arg(root).assert().success();
}

#[test]
fn push_lands_submission_on_remote_authority() {
    // A is the remote landing authority; B is a developer on a separate repo.
    let dir_a = tempdir().unwrap();
    let a = dir_a.path();
    omo().arg("init").arg(a).assert().success();

    let dir_b = tempdir().unwrap();
    let b = dir_b.path();
    omo().arg("init").arg(b).assert().success();
    prepare_submission(b, "dev", FOO, "sub-b", false);
    omo()
        .args(["remote", "add", "origin", a.to_str().unwrap(), "--repo"])
        .arg(b)
        .assert()
        .success();

    // Push lands it on A's trunk, running A's policy under A's lock.
    omo()
        .args(["push", "origin", "sub-b", "--repo"])
        .arg(b)
        .assert()
        .success()
        .stdout(predicate::str::contains("pushed sub-b to origin"))
        .stdout(predicate::str::contains("landed in queue trunk"));

    // A now carries the landed change; a third party could fetch + switch to it.
    omo()
        .args(["ref", "list", "--repo"])
        .arg(a)
        .assert()
        .success()
        .stdout(predicate::str::contains("public/trunk/ws/dev"));
}

#[test]
fn push_unapproved_to_strict_remote_queue_refuses() {
    let dir_a = tempdir().unwrap();
    let a = dir_a.path();
    omo().arg("init").arg(a).assert().success();
    // A registers a strict release queue (approval required by default).
    omo()
        .args(["queue", "add", "release-1", "--repo"])
        .arg(a)
        .assert()
        .success();

    let dir_b = tempdir().unwrap();
    let b = dir_b.path();
    omo().arg("init").arg(b).assert().success();
    prepare_submission(b, "dev", FOO, "sub-pending", true); // --pending
    omo()
        .args(["remote", "add", "origin", a.to_str().unwrap(), "--repo"])
        .arg(b)
        .assert()
        .success();

    // The remote's approval gate refuses it — the client cannot self-certify.
    omo()
        .args([
            "push",
            "origin",
            "sub-pending",
            "--queue",
            "release-1",
            "--repo",
        ])
        .arg(b)
        .assert()
        .failure()
        .stderr(predicate::str::contains("not approved"));
}

#[test]
fn push_refused_by_remote_validator_does_not_land() {
    let dir_a = tempdir().unwrap();
    let a = dir_a.path();
    omo().arg("init").arg(a).assert().success();
    // A's queue runs a validator that always fails — the remote re-validates
    // content against its own policy, so nothing lands.
    omo()
        .args(["queue", "add", "gated", "--validate", "false", "--repo"])
        .arg(a)
        .assert()
        .success();

    let dir_b = tempdir().unwrap();
    let b = dir_b.path();
    omo().arg("init").arg(b).assert().success();
    prepare_submission(b, "dev", FOO, "sub-v", false); // auto-approved
    omo()
        .args(["remote", "add", "origin", a.to_str().unwrap(), "--repo"])
        .arg(b)
        .assert()
        .success();

    omo()
        .args(["push", "origin", "sub-v", "--queue", "gated", "--repo"])
        .arg(b)
        .assert()
        .failure()
        .stderr(predicate::str::contains("validation FAILED"));

    // The refusal mutated nothing on A: no landed ref for the change.
    omo()
        .args(["ref", "list", "--repo"])
        .arg(a)
        .assert()
        .success()
        .stdout(predicate::str::contains("public/").not());
}

// --- Distributed Phase 3: reconcile concurrent work, conflicts as values -----

const QUX: &str = "fn qux() -> i32 {\n    4\n}\n";

/// Register workspace `name` over `shared.rs = content`, snapshot, and submit as
/// `sub` (auto-approved). Does not land — leaves it ready to reconcile.
fn submit_shared(root: &std::path::Path, name: &str, content: &str, sub: &str) {
    let wc = root.join(format!("wc-{name}"));
    std::fs::create_dir_all(&wc).unwrap();
    std::fs::write(wc.join("shared.rs"), content).unwrap();
    omo()
        .args(["workspace", "add", name, wc.to_str().unwrap(), "--repo"])
        .arg(root)
        .assert()
        .success();
    omo()
        .args(["stack", "--workspace", name, "--repo"])
        .arg(root)
        .assert()
        .success();
    omo()
        .args([
            "submit",
            sub,
            "--title",
            sub,
            &format!("ws/{name}"),
            "--repo",
        ])
        .arg(root)
        .assert()
        .success();
}

#[test]
fn reconcile_disjoint_definitions_merges_into_one_tree() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();
    // A base landed on trunk: fn foo + fn bar.
    land_change(root, "base", &format!("{FOO}{BAR}"), "sub0");

    // Two agents each add a *different* function to the same file.
    submit_shared(root, "a", &format!("{FOO}{BAR}{BAZ}"), "sub-a");
    submit_shared(root, "b", &format!("{FOO}{BAR}{QUX}"), "sub-b");

    // Reconcile merges both against the shared trunk base — clean, no conflicts.
    omo()
        .args(["reconcile", "sub-a", "sub-b", "--repo"])
        .arg(root)
        .assert()
        .success()
        .stdout(predicate::str::contains("merged clean"))
        .stdout(predicate::str::contains("0 conflict value(s)"))
        .stdout(predicate::str::contains("reconciled/trunk"));

    // The merged trunk holds *both* additions (last-wins overlay never could):
    // switch onto the reconciled head and check all four functions are present.
    omo()
        .args([
            "switch",
            "reconciled/trunk",
            "--workspace",
            "a",
            "--force",
            "--repo",
        ])
        .arg(root)
        .assert()
        .success();
    let merged = std::fs::read_to_string(root.join("wc-a").join("shared.rs")).unwrap();
    assert!(merged.contains("fn foo"), "foo missing: {merged}");
    assert!(merged.contains("fn bar"), "bar missing: {merged}");
    assert!(merged.contains("fn baz"), "baz missing: {merged}");
    assert!(merged.contains("fn qux"), "qux missing: {merged}");
}

#[test]
fn reconcile_same_definition_carries_conflict_values_not_refused() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();
    land_change(root, "base", FOO, "sub0");

    // Two agents edit the *same* function incompatibly.
    submit_shared(root, "a", "fn foo() -> i32 {\n    111\n}\n", "sub-a");
    submit_shared(root, "b", "fn foo() -> i32 {\n    999\n}\n", "sub-b");

    // git would reject the second as a non-fast-forward; omoplata reconciles it,
    // carrying the conflict as a value (exit 3, landable) rather than refusing.
    omo()
        .args(["reconcile", "sub-a", "sub-b", "--repo"])
        .arg(root)
        .assert()
        .code(3)
        .stdout(predicate::str::contains("1 conflict value(s)"))
        .stdout(predicate::str::contains("conflict values in shared.rs"));
}

#[test]
fn reconcile_strict_queue_refuses_carried_values() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();
    // A strict release queue with a base landed on it.
    omo()
        .args(["queue", "add", "release-1", "--repo"])
        .arg(root)
        .assert()
        .success();
    submit_shared(root, "base", FOO, "sub0");
    omo()
        .args(["land", "sub0", "--queue", "release-1", "--repo"])
        .arg(root)
        .assert()
        .success();

    submit_shared(root, "a", "fn foo() -> i32 {\n    111\n}\n", "sub-a");
    submit_shared(root, "b", "fn foo() -> i32 {\n    999\n}\n", "sub-b");

    // The conflict would land as a carried value — a strict queue refuses that.
    omo()
        .args([
            "reconcile",
            "sub-a",
            "sub-b",
            "--queue",
            "release-1",
            "--repo",
        ])
        .arg(root)
        .assert()
        .failure()
        .stderr(predicate::str::contains("refuses carried conflict values"));
}

// --- Auto-wired reconciliation: land/push maintain the merged trunk ----------

#[test]
fn land_batch_auto_reconciles_into_merged_trunk() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();
    land_change(root, "base", &format!("{FOO}{BAR}"), "sub0");

    // Two agents add different functions to the same file, then land together —
    // no explicit `omo reconcile` step.
    submit_shared(root, "a", &format!("{FOO}{BAR}{BAZ}"), "sub-a");
    submit_shared(root, "b", &format!("{FOO}{BAR}{QUX}"), "sub-b");
    omo()
        .args(["land", "sub-a", "sub-b", "--repo"])
        .arg(root)
        .assert()
        .success()
        .stdout(predicate::str::contains("reconciled into reconciled/trunk"));

    // The reconciled head is auto-maintained and holds *both* additions.
    omo()
        .args([
            "switch",
            "reconciled/trunk",
            "--workspace",
            "a",
            "--force",
            "--repo",
        ])
        .arg(root)
        .assert()
        .success();
    let merged = std::fs::read_to_string(root.join("wc-a").join("shared.rs")).unwrap();
    for f in ["fn foo", "fn bar", "fn baz", "fn qux"] {
        assert!(
            merged.contains(f),
            "{f} missing from merged trunk: {merged}"
        );
    }
}

#[test]
fn land_same_definition_batch_carries_values_on_permissive_queue() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();
    land_change(root, "base", FOO, "sub0");

    // Two agents edit the same function incompatibly. On permissive trunk the
    // batch still lands — the conflict rides through as a carried value (git
    // would reject the second as a non-fast-forward).
    submit_shared(root, "a", "fn foo() -> i32 {\n    111\n}\n", "sub-a");
    submit_shared(root, "b", "fn foo() -> i32 {\n    999\n}\n", "sub-b");
    omo()
        .args(["land", "sub-a", "sub-b", "--repo"])
        .arg(root)
        .assert()
        .success()
        .stderr(predicate::str::contains("1 conflict value(s)"));
}

#[test]
fn land_same_definition_batch_refuses_on_strict_queue() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();
    omo()
        .args(["queue", "add", "release-1", "--repo"])
        .arg(root)
        .assert()
        .success();
    submit_shared(root, "base", FOO, "sub0");
    omo()
        .args(["land", "sub0", "--queue", "release-1", "--repo"])
        .arg(root)
        .assert()
        .success();

    // The same-definition batch would carry a value; a strict release queue
    // refuses it (release lines stay clean).
    submit_shared(root, "a", "fn foo() -> i32 {\n    111\n}\n", "sub-a");
    submit_shared(root, "b", "fn foo() -> i32 {\n    999\n}\n", "sub-b");
    omo()
        .args(["land", "sub-a", "sub-b", "--queue", "release-1", "--repo"])
        .arg(root)
        .assert()
        .failure()
        .stderr(predicate::str::contains("refuses carried conflict values"));
}

// --- Line-disjoint batch landing (ADR-0016) ---------------------------------

const LONG_FN: &str =
    "fn foo() -> i32 {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n    a + b + c\n}\n";

/// Register a strict `release-1` queue and land `LONG_FN` on it as the base.
fn strict_queue_with_long_fn(root: &std::path::Path) {
    omo().arg("init").arg(root).assert().success();
    omo()
        .args(["queue", "add", "release-1", "--repo"])
        .arg(root)
        .assert()
        .success();
    submit_shared(root, "base", LONG_FN, "sub0");
    omo()
        .args(["land", "sub0", "--queue", "release-1", "--repo"])
        .arg(root)
        .assert()
        .success();
}

#[test]
fn land_line_disjoint_edits_to_one_definition_on_strict_queue() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    strict_queue_with_long_fn(root);

    // Two agents edit the SAME function on lines with an unchanged line
    // between them: they batch, and even a strict queue lands them together.
    submit_shared(root, "a", &LONG_FN.replace("a = 1", "a = 10"), "sub-a");
    submit_shared(root, "b", &LONG_FN.replace("c = 3", "c = 30"), "sub-b");
    omo()
        .args(["land", "sub-a", "sub-b", "--queue", "release-1", "--repo"])
        .arg(root)
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "landed 2 submission(s) on queue release-1",
        ))
        .stderr(predicate::str::contains("0 conflict value(s)"));

    // The merged release line holds both edits of the one definition.
    omo()
        .args([
            "switch",
            "reconciled/release-1",
            "--workspace",
            "a",
            "--force",
            "--repo",
        ])
        .arg(root)
        .assert()
        .success();
    let merged = std::fs::read_to_string(root.join("wc-a").join("shared.rs")).unwrap();
    assert_eq!(
        merged,
        LONG_FN
            .replace("a = 1", "a = 10")
            .replace("c = 3", "c = 30"),
        "both line-disjoint edits must survive"
    );
}

#[test]
fn land_adjacent_edits_to_one_definition_refuses_on_strict_queue() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    strict_queue_with_long_fn(root);

    // Adjacent lines (no unchanged line between) are not line-disjoint: the
    // line merge carries a conflict value and the strict queue refuses it.
    submit_shared(root, "a", &LONG_FN.replace("a = 1", "a = 10"), "sub-a");
    submit_shared(root, "b", &LONG_FN.replace("b = 2", "b = 20"), "sub-b");
    omo()
        .args(["land", "sub-a", "sub-b", "--queue", "release-1", "--repo"])
        .arg(root)
        .assert()
        .failure()
        .stderr(predicate::str::contains("refuses carried conflict values"));
}

// --- Cross-time base tracking: reconcile against a change's true base --------

#[test]
fn reconcile_uses_change_true_base_not_current_head() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();

    // Trunk T0 = { foo }.
    land_change(root, "base", FOO, "s0");

    // Alice authors against T0 (snapshots now, while trunk is still { foo }) and
    // does NOT land yet — her first commit is recorded against T0.
    submit_shared(root, "a", &format!("{FOO}{BAR}"), "sub-a");

    // Bob lands a *different* definition AFTER Alice's snapshot, advancing trunk
    // to { foo, baz }.
    land_change(root, "b", &format!("{FOO}{BAZ}"), "sub-b");

    // Alice reconciles against the advanced trunk. With her *true* base (T0, via
    // the op log's refs_at at her first-commit seq) this is a clean disjoint
    // merge — Bob's `baz` is preserved. Reconciling against the current head
    // instead would make Alice look like she reverted `baz` (a spurious
    // conflict, or a lost definition).
    omo()
        .args(["reconcile", "sub-a", "--repo"])
        .arg(root)
        .assert()
        .success()
        .stdout(predicate::str::contains("0 conflict value(s)"));

    omo()
        .args([
            "switch",
            "reconciled/trunk",
            "--workspace",
            "a",
            "--force",
            "--repo",
        ])
        .arg(root)
        .assert()
        .success();
    let merged = std::fs::read_to_string(root.join("wc-a").join("shared.rs")).unwrap();
    for f in ["fn foo", "fn bar", "fn baz"] {
        assert!(
            merged.contains(f),
            "{f} missing after cross-time reconcile (baz would be lost against current head): {merged}"
        );
    }
}

// --- Networked transport: omo serve + http fetch/push (ADR-0010) -------------

/// Spawn `omo serve` on a free loopback port over `repo`, returning the child
/// and its `http://host:port` URL (read from the daemon's first stdout line).
fn spawn_serve(repo: &std::path::Path) -> (std::process::Child, String) {
    spawn_serve_token(repo, None)
}

/// Like [`spawn_serve`], but with an optional bearer token (`--token`).
fn spawn_serve_token(repo: &std::path::Path, token: Option<&str>) -> (std::process::Child, String) {
    use std::io::BufRead;
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_omo"));
    cmd.args(["serve", "--addr", "127.0.0.1:0"]);
    if let Some(t) = token {
        cmd.args(["--token", t]);
    }
    let mut child = cmd
        .arg("--repo")
        .arg(repo)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("spawn omo serve");
    let stdout = child.stdout.take().unwrap();
    let mut line = String::new();
    std::io::BufReader::new(stdout)
        .read_line(&mut line)
        .expect("read serve startup line");
    // "omo serve: <path> on http://127.0.0.1:PORT"
    let authority = line
        .rsplit("http://")
        .next()
        .expect("startup line has a URL")
        .trim()
        // The authenticated banner appends " (authenticated)".
        .trim_end_matches(" (authenticated)")
        .to_owned();
    (child, format!("http://{authority}"))
}

#[test]
fn push_and_fetch_over_http() {
    // A serving repo with a base landed on trunk.
    let dir_a = tempdir().unwrap();
    let a = dir_a.path();
    omo().arg("init").arg(a).assert().success();
    land_change(a, "base", FOO, "s0");

    let (mut server, url) = spawn_serve(a);

    // A client on a separate repo pushes a submission over http; the daemon
    // lands it through its own policy.
    let dir_b = tempdir().unwrap();
    let b = dir_b.path();
    omo().arg("init").arg(b).assert().success();
    submit_shared(b, "wd", &format!("{FOO}{BAR}"), "sub-b");
    omo()
        .args(["push", &url, "sub-b", "--repo"])
        .arg(b)
        .assert()
        .success()
        .stdout(predicate::str::contains("landed in queue trunk"));

    // The server now carries the landed change and an advanced merged trunk.
    omo()
        .args(["ref", "list", "--repo"])
        .arg(a)
        .assert()
        .success()
        .stdout(predicate::str::contains("public/trunk/ws/wd"))
        .stdout(predicate::str::contains("reconciled/trunk"));

    // A third repo fetches the server's landed state over http.
    let dir_c = tempdir().unwrap();
    let c = dir_c.path();
    omo().arg("init").arg(c).assert().success();
    omo()
        .args(["fetch", &url, "--repo"])
        .arg(c)
        .assert()
        .success()
        .stdout(predicate::str::contains("into remotes/"));
    omo()
        .args(["ref", "list", "--repo"])
        .arg(c)
        .assert()
        .success()
        .stdout(predicate::str::contains("remotes/"))
        .stdout(predicate::str::contains("public/trunk/ws/wd"));

    let _ = server.kill();
    let _ = server.wait();
}

#[test]
fn push_over_http_refused_by_server_policy() {
    // The server's target queue is strict (approval required).
    let dir_a = tempdir().unwrap();
    let a = dir_a.path();
    omo().arg("init").arg(a).assert().success();
    omo()
        .args(["queue", "add", "release-1", "--repo"])
        .arg(a)
        .assert()
        .success();

    let (mut server, url) = spawn_serve(a);

    // The client pushes an *unapproved* submission — the server refuses it, and
    // the refusal comes back over the wire.
    let dir_b = tempdir().unwrap();
    let b = dir_b.path();
    omo().arg("init").arg(b).assert().success();
    let wc = b.join("wc-wd");
    std::fs::create_dir_all(&wc).unwrap();
    std::fs::write(wc.join("shared.rs"), FOO).unwrap();
    omo()
        .args(["workspace", "add", "wd", wc.to_str().unwrap(), "--repo"])
        .arg(b)
        .assert()
        .success();
    omo()
        .args(["stack", "--workspace", "wd", "--repo"])
        .arg(b)
        .assert()
        .success();
    omo()
        .args([
            "submit",
            "sub-p",
            "--title",
            "p",
            "--pending",
            "ws/wd",
            "--repo",
        ])
        .arg(b)
        .assert()
        .success();

    omo()
        .args(["push", &url, "sub-p", "--queue", "release-1", "--repo"])
        .arg(b)
        .assert()
        .failure()
        .stderr(predicate::str::contains("not approved"));

    let _ = server.kill();
    let _ = server.wait();
}

#[test]
fn authed_serve_rejects_missing_and_wrong_token() {
    // A server that requires a bearer token.
    let dir_a = tempdir().unwrap();
    let a = dir_a.path();
    omo().arg("init").arg(a).assert().success();
    land_change(a, "base", FOO, "s0");
    let (mut server, url) = spawn_serve_token(a, Some("s3cret"));

    // A fetch with no token is rejected (the daemon answers 401).
    let dir_c = tempdir().unwrap();
    let c = dir_c.path();
    omo().arg("init").arg(c).assert().success();
    omo()
        .args(["fetch", &url, "--repo"])
        .arg(c)
        .assert()
        .failure()
        .stderr(predicate::str::contains("401"));

    // A fetch with the *wrong* token is likewise rejected.
    omo()
        .args(["fetch", &url, "--repo"])
        .arg(c)
        .env("OMO_TOKEN", "nope")
        .assert()
        .failure()
        .stderr(predicate::str::contains("401"));

    let _ = server.kill();
    let _ = server.wait();
}

#[test]
fn authed_serve_accepts_correct_token() {
    // A token-guarded server with a base landed on trunk.
    let dir_a = tempdir().unwrap();
    let a = dir_a.path();
    omo().arg("init").arg(a).assert().success();
    land_change(a, "base", FOO, "s0");
    let (mut server, url) = spawn_serve_token(a, Some("s3cret"));

    // The client presents the token via `omo remote add --token`, then pushes.
    let dir_b = tempdir().unwrap();
    let b = dir_b.path();
    omo().arg("init").arg(b).assert().success();
    omo()
        .args([
            "remote", "add", "origin", &url, "--token", "s3cret", "--repo",
        ])
        .arg(b)
        .assert()
        .success();
    submit_shared(b, "wd", &format!("{FOO}{BAR}"), "sub-b");
    omo()
        .args(["push", "origin", "sub-b", "--repo"])
        .arg(b)
        .assert()
        .success()
        .stdout(predicate::str::contains("landed in queue trunk"));

    // A different client presents the token via the OMO_TOKEN env var and
    // fetches the now-landed state.
    let dir_c = tempdir().unwrap();
    let c = dir_c.path();
    omo().arg("init").arg(c).assert().success();
    omo()
        .args(["fetch", &url, "--repo"])
        .arg(c)
        .env("OMO_TOKEN", "s3cret")
        .assert()
        .success()
        .stdout(predicate::str::contains("into remotes/"));

    let _ = server.kill();
    let _ = server.wait();
}

/// ADR-0024: `omo repack` migrates loose objects into one pack, `--loose`
/// reverses it, and objects read the same through every layout.
#[test]
fn repack_migrates_and_unpacks_without_changing_content() {
    let dir = tempdir().unwrap();
    omo().arg("init").arg(dir.path()).assert().success();
    let file = dir.path().join("hello.txt");
    std::fs::write(&file, b"packed or not\n").unwrap();
    let out = omo()
        .args(["hash", "--repo"])
        .arg(dir.path())
        .arg(&file)
        .output()
        .unwrap();
    assert!(out.status.success());
    let id = String::from_utf8(out.stdout).unwrap().trim().to_owned();
    let cat = |expect: &str| {
        omo()
            .args(["cat", "--repo"])
            .arg(dir.path())
            .arg(&id)
            .assert()
            .success()
            .stdout(predicate::str::contains(expect.to_owned()));
    };

    omo()
        .args(["repack", "--repo"])
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("packed 1 object(s)"))
        .stdout(predicate::str::contains("stored,"))
        .stdout(predicate::str::contains("uncompressed ("));
    cat("packed or not");
    omo()
        .args(["repack", "--repo"])
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("already packed"));
    omo()
        .args(["repack", "--loose", "--repo"])
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "unpacked 1 object(s) from 1 pack(s)",
        ));
    cat("packed or not");
}
