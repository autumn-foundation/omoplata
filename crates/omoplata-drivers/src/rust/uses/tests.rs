use omoplata_algebra::{merge3, Doc};
use proptest::prelude::*;

use crate::{admitted_merge, DriverOutput, MergeInput};

fn output(base: &str, left: &str, right: &str) -> DriverOutput {
    let input = MergeInput {
        base,
        left,
        right,
        path: "lib.rs",
    };
    admitted_merge(&input).unwrap().output
}

/// The same declarations before an item, and as the end of a file.
const ENDS: [&str; 2] = ["\npub fn f() {}\n", ""];

#[track_caller]
fn merges(base: &str, left: &str, right: &str, want: &str) {
    for end in ENDS {
        let with = |uses: &str| format!("//! Docs.\n\nmod m;\n{uses}{end}");
        for (l, r) in [(left, right), (right, left)] {
            let out = output(&with(base), &with(l), &with(r));
            assert!(out.is_clean(), "{}", out.merged);
            assert_eq!(out.driver, "rust-structural");
            assert_eq!(out.merged, with(want));
        }
    }
}

#[track_caller]
fn conflicts(base: &str, left: &str, right: &str) {
    for end in ENDS {
        let with = |uses: &str| format!("mod m;\n{uses}{end}");
        for (l, r) in [(left, right), (right, left)] {
            let out = output(&with(base), &with(l), &with(r));
            assert!(!out.conflicts.is_empty(), "{}", out.merged);
        }
    }
}

#[test]
fn declarations_added_at_one_place_are_kept_in_order() {
    merges(
        "use a::A;\n",
        "use a::A;\nuse c::{C, D};\n",
        "use a::A;\nuse b::B;\n",
        "use a::A;\nuse b::B;\nuse c::{C, D};\n",
    );
}

#[test]
fn a_raw_name_is_the_name_it_stands_for() {
    conflicts(
        "use z::Z;\n",
        "use a::Error;\nuse z::Z;\n",
        "use b::r#Error;\nuse z::Z;\n",
    );
}

#[test]
fn a_blank_line_in_a_comment_or_attribute_does_not_cut_it() {
    for [a, b] in [
        ["/* Intro\n\nA */\n", "/* Intro\n\nB */\n"],
        [
            "#[cfg(any(\n    unix,\n\n    test\n))]\n",
            "#[cfg(any(\n    unix,\n\n    doc\n))]\n",
        ],
    ] {
        for end in ENDS {
            let with = |uses: &str| format!("{uses}use z::Z;\n{end}");
            let left = with(&format!("{a}use a::A;\n"));
            let right = with(&format!("{b}use b::B;\n"));
            let out = output(&with(""), &left, &right);
            assert!(out.is_clean(), "{}", out.merged);
            assert_eq!(out.merged, with(&format!("{a}use a::A;\n{b}use b::B;\n")));
        }
    }
}

#[test]
fn a_file_header_stays_above_the_declarations() {
    for header in [
        "#![allow(unused)]\n",
        "#![cfg_attr(\n    test,\n    allow(unused)\n)]\n",
        "//! Docs.\n",
        "/*! Docs. */\n",
        "#!/usr/bin/env run\n#![allow(unused)]\n",
    ] {
        for end in ENDS {
            let with = |uses: &str| format!("{header}{uses}{end}");
            let left = with("use a::A;\nuse z::Z;\n");
            let right = with("use b::B;\nuse z::Z;\n");
            let out = output(&with("use z::Z;\n"), &left, &right);
            assert!(out.is_clean(), "{}", out.merged);
            assert_eq!(out.merged, with("use a::A;\nuse b::B;\nuse z::Z;\n"));
        }
    }
}

#[test]
fn a_comment_that_may_be_for_any_declaration_is_not_copied() {
    conflicts(
        "// Imports.\nuse z::Z;\n",
        "// Imports.\nuse a::A;\nuse z::Z;\n",
        "// Imports.\nuse b::B;\nuse z::Z;\n",
    );
    for end in ENDS {
        let with = |uses: &str| format!("// Imports.\n{uses}{end}");
        let left = with("use a::A;\nuse z::Z;\n");
        let out = output(&with("use z::Z;\n"), &left, &with("use b::B;\nuse z::Z;\n"));
        assert!(!out.conflicts.is_empty(), "{}", out.merged);
    }
    // Two new declarations can each have an attribute of their own.
    merges(
        "use z::Z;\n",
        "#[cfg(test)]\nuse a::A;\nuse z::Z;\n",
        "#[cfg(test)]\nuse b::B;\nuse z::Z;\n",
        "#[cfg(test)]\nuse a::A;\n#[cfg(test)]\nuse b::B;\nuse z::Z;\n",
    );
}

#[test]
fn a_changed_list_is_an_edit_whatever_its_form() {
    merges(
        "use a::{A, X};\nuse b::B;\n",
        "use a::A;\nuse b::B;\n",
        "use a::{A, X};\nuse b::{B, Y};\n",
        "use a::A;\nuse b::{B, Y};\n",
    );
    // Also where another declaration is for the same module.
    let base = "use a::x;\nuse a::{A, X};\n";
    conflicts(
        base,
        "use a::x;\nuse z::Z;\n",
        "use a::A;\nuse a::x;\nuse y::Y;\n",
    );
}

#[test]
fn edits_of_neighbouring_declarations_merge() {
    merges(
        "use a::{A, X};\nuse b::B;\nuse c::C;\n",
        "use a::A;\nuse b::B;\nuse c::C;\n",
        "use a::{A, X};\nuse b::{\n    B, Y,\n};\n",
        "use a::A;\nuse b::{\n    B, Y,\n};\n",
    );
}

#[test]
fn a_declaration_both_added_is_kept_once() {
    merges(
        "use a::A;\n",
        "use a::{A, X};\nuse b::B;\n",
        "use a::A;\nuse b::B;\n",
        "use a::{A, X};\nuse b::B;\n",
    );
}

#[test]
fn two_versions_of_one_list_conflict() {
    let base = "use a::{A, B};\n";
    conflicts(base, "use a::{A, B, C};\n", "use a::{A, B, D};\n");
    conflicts(base, "use a::A;\n", "use a::{A, B, D};\n");
    let with = |new: &str| format!("{base}{new}");
    conflicts(base, &with("use b::{C, D};\n"), &with("use b::{C, E};\n"));
    // Deleted on one side, edited on the other.
    let two = with("use b::B;\nuse c::{C, D};\n");
    conflicts(&two, base, &with("use b::B;\nuse c::C;\n"));
}

#[test]
fn a_name_imported_from_two_places_conflicts() {
    conflicts(
        "use a::A;\n",
        "use a::A;\nuse b::{B, Error};\n",
        "use a::A;\nuse c::{C, d as Error};\n",
    );
    conflicts("use a::A;\n", "use b::A;\n", "use c::A;\n");
}

#[test]
fn unclear_declarations_conflict() {
    // Two on one line, and two that import from one place.
    conflicts(
        "use a::A;\n",
        "use a::A; use b::B;\n",
        "use a::A;\nuse c::C;\n",
    );
    conflicts(
        "use a::A;\n",
        "use a::A;\nuse b::{B};\nuse b::{C};\n",
        "use a::A;\nuse c::D;\n",
    );
}

#[test]
fn attributes_and_comments_stay_with_their_declaration() {
    merges(
        "use a::A;\n",
        "use a::A;\n// Why b.\n#[cfg(unix)]\nuse b::B; // here\n",
        "use a::A;\nuse c::C;\n",
        "use a::A;\n// Why b.\n#[cfg(unix)]\nuse b::B; // here\nuse c::C;\n",
    );
}

#[test]
fn an_item_edit_on_one_side_merges_with_the_declarations() {
    let file = |uses: &str, body: &str| format!("use a::A;\n{uses}\nfn f() {{ {body} }}\n");
    let out = output(
        &file("", "1"),
        &file("use b::B;\n", "2"),
        &file("use c::C;\n", "1"),
    );
    assert!(out.is_clean(), "{}", out.merged);
    assert_eq!(out.merged, file("use b::B;\nuse c::C;\n", "2"));
    let out = output(
        &file("", "1"),
        &file("use b::B;\n", "2"),
        &file("use c::C;\n", "3"),
    );
    assert!(!out.conflicts.is_empty());
}

fn declarations() -> impl Strategy<Value = String> {
    let one = prop_oneof![
        "(pub )?use [a-d]::[A-D];\n",
        "use [a-d]::\\{[A-B], [C-D]\\};\n",
        Just("\n".to_owned()),
        Just("// note\n".to_owned()),
        Just("#[cfg(unix)]\nuse e::E;\n".to_owned()),
    ];
    prop::collection::vec(one, 0..6).prop_map(|v| v.concat())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    /// The kernel admits what this proposes, no line of either side is lost, and
    /// what lines can merge is not touched.
    #[test]
    fn clean_merges_are_admitted_and_whole(
        b in declarations(),
        l in declarations(),
        r in declarations(),
        end in 0..2usize,
    ) {
        let [b, l, r] = [b, l, r].map(|uses| format!("mod m;\n{uses}{}", ENDS[end]));
        let out = output(&b, &l, &r);
        let lines = merge3(&Doc::from_str(&b), &Doc::from_str(&l), &Doc::from_str(&r));
        if out.is_clean() && !lines.is_clean() {
            prop_assert_eq!(out.driver, "rust-structural");
            let count = |text: &str, line: &str| text.lines().filter(|l| *l == line).count();
            for line in l.lines().chain(r.lines()).filter(|l| l.contains("use")) {
                let [b, l, r, m] = [&b, &l, &r, &out.merged].map(|t| count(t, line));
                prop_assert!(m >= l.max(r).min((l + r).saturating_sub(b)), "{}", line);
            }
        }
    }
}
