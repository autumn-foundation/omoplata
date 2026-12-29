use omoplata_algebra::{line_certificate, merge3, Doc};
use proptest::prelude::*;

use super::MarkdownDriver;
use crate::{admitted_merge, select_driver, GatedMerge, MergeDriver as _, MergeInput};

fn gated(base: &str, left: &str, right: &str) -> GatedMerge {
    let input = MergeInput {
        base,
        left,
        right,
        path: "doc.md",
    };
    admitted_merge(&input).unwrap()
}

/// The merge, which the kernel must have admitted as the driver proposed it.
#[track_caller]
fn merged(base: &str, left: &str, right: &str) -> String {
    let out = gated(base, left, right);
    assert!(
        out.is_admitted(),
        "{:?}\n{}",
        out.verdict,
        out.output.merged
    );
    assert_eq!(out.output.driver, "markdown");
    assert!(out.output.certificate.is_some());
    out.output.merged
}

/// Both orders of the sides must leave exactly the line merge's conflict.
#[track_caller]
fn conflicts(base: &str, left: &str, right: &str) {
    for (l, r) in [(left, right), (right, left)] {
        let out = gated(base, l, r).output;
        assert!(!out.conflicts.is_empty(), "merged:\n{}", out.merged);
        let lines = merge3(&Doc::from_str(base), &Doc::from_str(l), &Doc::from_str(r));
        assert_eq!(out.conflicts, lines.conflicts);
        assert_eq!(out.merged, lines.merged.to_string());
    }
}

fn table(rows: &[&str]) -> String {
    let mut out = "# T\n\n| Id | What |\n|---|---|\n".to_owned();
    for row in rows {
        out.push_str(row);
        out.push('\n');
    }
    out
}

#[test]
fn markdown_paths_use_this_driver() {
    for path in ["README.md", "a/b.markdown"] {
        assert_eq!(select_driver(path).name(), "markdown");
    }
    assert_eq!(select_driver("notes.txt").name(), "line");
}

#[test]
fn a_clean_line_merge_is_returned_as_it_is() {
    let base = "# A\n\none\n\ntwo\n";
    let (left, right) = ("# A\n\n1\n\ntwo\n", "# A\n\none\n\n2\n");
    let input = MergeInput {
        base,
        left,
        right,
        path: "doc.md",
    };
    let out = MarkdownDriver::new().merge(&input).unwrap();
    assert_eq!(
        (out.driver, out.merged.as_str()),
        ("line", "# A\n\n1\n\n2\n")
    );
    assert_eq!(out.certificate, line_certificate(base, left, right));
}

#[test]
fn rows_added_at_one_place_are_kept_in_the_tables_order() {
    let (a, b) = ("| [A-1](a) | x |", "| [A-9](b) | y |");
    let (c, d) = ("| [A-10](c) | l |", "| [A-11](d) | r |");
    let want = table(&[a, b, c, d]);
    let base = table(&[a, b]);
    let (left, right) = (table(&[a, b, c]), table(&[a, b, d]));
    assert_eq!(merged(&base, &left, &right), want);
    assert_eq!(merged(&base, &right, &left), want);
}

#[test]
fn rows_of_an_unsorted_table_go_left_first() {
    let (z, a) = ("| z | 1 |", "| a | 2 |");
    let out = merged(
        &table(&[z, a]),
        &table(&[z, a, "| y | l |"]),
        &table(&[z, a, "| b | r |"]),
    );
    assert_eq!(out, table(&[z, a, "| y | l |", "| b | r |"]));
}

#[test]
fn a_row_edit_next_to_a_new_row_merges() {
    let out = merged(
        &table(&["| a | 1 |", "| b | 2 |"]),
        &table(&["| a | 1 |", "| b | two |"]),
        &table(&["| a | 1 |", "| b | 2 |", "| c | 3 |"]),
    );
    assert_eq!(out, table(&["| a | 1 |", "| b | two |", "| c | 3 |"]));
}

#[test]
fn edits_of_neighbouring_rows_merge() {
    let out = merged(
        &table(&["| a | 1 |", "| b | 2 |"]),
        &table(&["| a | one |", "| b | 2 |"]),
        &table(&["| a | 1 |", "| b | two |"]),
    );
    assert_eq!(out, table(&["| a | one |", "| b | two |"]));
}

#[test]
fn rows_that_may_be_the_same_thing_conflict() {
    let one = "| [A-1](a) | x |";
    let with = |row: &str| table(&[one, row]);
    let base = table(&[one]);
    // One id for two things, as when two branches take the next number.
    conflicts(&base, &with("| [A-2](b) | l |"), &with("| [A-2](c) | r |"));
    conflicts(&base, &with("| B | l |"), &with("| b | r |"));
    // No name.
    conflicts(&base, &with("|  | l |"), &with("| c | r |"));
    // One row, edited differently or renamed twice.
    conflicts(
        &base,
        &table(&["| [A-1](a) | l |"]),
        &table(&["| [A-1](a) | r |"]),
    );
    conflicts(&base, &table(&["| l | x |"]), &table(&["| r | x |"]));
    // Edited on one side, deleted on the other.
    conflicts(&with("| b | 1 |"), &with("| b | 2 |"), &base);
}

#[test]
fn a_name_added_at_two_places_of_one_table_conflicts() {
    let rows = ["| a | 1 |", "| b | 2 |", "| c | 3 |"];
    let base = table(&rows);
    let left = table(&["| n | l |", rows[0], rows[1], rows[2], "| x | l |"]);
    let right = table(&[rows[0], rows[1], rows[2], "| n | r |"]);
    conflicts(&base, &left, &right);
}

#[test]
fn a_row_does_not_join_a_table_that_got_a_column() {
    let base = "| a | b |\n|---|---|\n| 1 | 2 |\n";
    let left = "| a | b | c |\n|---|---|---|\n| 1 | 2 | 3 |\n";
    let right = "| a | b |\n|---|---|\n| 1 | 2 |\n| 4 | 5 |\n";
    conflicts(base, left, right);
}

#[test]
fn named_items_are_kept_and_others_conflict() {
    let base = "- **One.** a\n";
    let left = "- **One.** a\n- **Two.** b,\n  and more\n";
    let right = "- **One.** a\n- [ ] `three` c\n";
    assert_eq!(
        merged(base, left, right),
        "- **One.** a\n- **Two.** b,\n  and more\n- [ ] `three` c\n"
    );
    conflicts("- a\n", "- a\n- we use X\n", "- a\n- we use Y\n");
    conflicts(base, left, "- **One.** a\n- **two.** other\n");
}

#[test]
fn an_item_edit_next_to_another_merges() {
    let base = "- one\n  1\n- two\n";
    assert_eq!(
        merged(base, "- one\n  uno\n- two\n", "- one\n  1\n- dos\n"),
        "- one\n  uno\n- dos\n"
    );
}

#[test]
fn steps_added_to_a_numbered_list_conflict() {
    conflicts(
        "1. **a** x\n",
        "1. **a** x\n2. **b** x\n",
        "1. **a** x\n2. **c** x\n",
    );
}

#[test]
fn additions_after_a_deleted_or_replaced_entry_conflict() {
    let base = "- **a** 1\n- **b** 2\n";
    conflicts(
        base,
        "- **a** 1\n- **c** 3\n- **d** 4\n",
        "- **a** 1\n- **b** 2\n- **e** 5\n",
    );
    conflicts(base, "- **a** 1\n", "- **a** 1\n- **b** 2\n  more\n");
}

#[test]
fn sections_added_at_one_place_are_kept_whole() {
    let base = "# T\n\n## A\n\na\n";
    let left = "# T\n\n## A\n\na\n\n## L\n\nsame\n\n### Notes\n\nl\n";
    let right = "# T\n\n## A\n\na\n\n## R\n\nsame\n\n### Notes\n\nr\n";
    assert_eq!(
        merged(base, left, right),
        "# T\n\n## A\n\na\n\n## L\n\nsame\n\n### Notes\n\nl\n\n## R\n\nsame\n\n### Notes\n\nr\n"
    );
}

#[test]
fn a_section_both_sides_have_is_kept_once() {
    let base = "# T\n\na\n\n## End\n\ne\n";
    let shared = "## S\n\ns\n\n";
    let with = |new: &str| base.replace("## End", &format!("{new}## End"));
    let more = |name: &str| format!("## {name}\n\n{name}\n\n");
    assert_eq!(
        merged(
            base,
            &with(&format!("{}{shared}", more("L"))),
            &with(&format!("{shared}{}", more("R")))
        ),
        with(&format!("{}{shared}{}", more("L"), more("R")))
    );
    // Not if they wrote it differently, or in another order.
    conflicts(base, &with(shared), &with("## S\n\nother\n\n"));
    conflicts(
        base,
        &with(&format!("{shared}{}", more("L"))),
        &with(&format!("{}{shared}", more("L"))),
    );
}

#[test]
fn sections_whose_place_is_unclear_conflict() {
    let base = "# T\n\n## 1. A\n\na\n";
    let with = |new: &str| format!("{base}\n{new}");
    // Both are "the next number".
    conflicts(base, &with("## 2. L\n\nl\n"), &with("## 2. R\n\nr\n"));
    conflicts(base, &with("## 2. L\n\nl\n"), &with("## 3. R\n\nr\n"));
    // One would become part of the other.
    conflicts(base, &with("## L\n\nl\n"), &with("### R\n\nr\n"));
    // The text after the new sections would move into the last one.
    let base = "# T\n\na\n\nb\n";
    let with = |new: &str| base.replace("\nb", &format!("\n{new}\nb"));
    conflicts(base, &with("## L\n\nl\n"), &with("## R\n\nr\n"));
}

#[test]
fn text_for_the_old_section_goes_before_a_new_section() {
    let base = "# T\n\na\n\n## End\n";
    let left = "# T\n\na\n\n## New\n\nn\n\n## End\n";
    let right = "# T\n\na\n\nMore about a.\n\n## End\n";
    let want = "# T\n\na\n\nMore about a.\n\n## New\n\nn\n\n## End\n";
    assert_eq!(merged(base, left, right), want);
    assert_eq!(merged(base, right, left), want);
}

#[test]
fn a_section_added_at_two_places_conflicts() {
    let base = "# T\n\n## A\n\na\n\n## B\n\nb\n";
    let left = "# T\n\n## New\n\nl\n\n## A\n\na\n\n## B\n\nb\n\n## L\n\nl\n";
    let right = "# T\n\n## A\n\na\n\n## B\n\nb\n\n## New\n\nr\n";
    conflicts(base, left, right);
}

#[test]
fn paragraphs_are_told_apart_only_where_the_section_does_so() {
    let base = "# T\n\n`a.rs`: one\n";
    let (left, right) = ("\n`b.rs`: two\n\ndetails\n", "\n`c.rs`: three\n");
    assert_eq!(
        merged(base, &format!("{base}{left}"), &format!("{base}{right}")),
        format!("{base}{left}{right}")
    );
    let plain = "# T\n\none\n";
    conflicts(plain, &format!("{plain}{left}"), &format!("{plain}{right}"));
    conflicts(base, &format!("{base}\nfoo\n"), &format!("{base}\nbar\n"));
}

#[test]
fn markdown_in_a_code_block_is_not_structure() {
    let base = "# T\n\n```md\n| a | b |\n|---|---|\n| 1 | x |\n```\n";
    let with = |new: &str| base.replace("x |\n", &format!("x |\n{new}\n"));
    conflicts(base, &with("| 2 | l |"), &with("| 3 | r |"));
    conflicts(base, &with("## L"), &with("## R"));
}

#[test]
fn one_conflict_can_stay_when_another_is_settled() {
    let table = |rows: &str| format!("| a | b |\n|---|---|\n| 1 | x |\n{rows}");
    let doc = |text: &str, rows: &str| format!("# T\n\n{text}\n\n{}", table(rows));
    let out = gated(
        &doc("old", ""),
        &doc("left", "| 2 | l |\n"),
        &doc("right", "| 3 | r |\n"),
    )
    .output;
    assert_eq!(out.driver, "markdown");
    assert_eq!(out.conflicts.len(), 1);
    assert!(out.certificate.is_none());
    assert_eq!(
        out.merged,
        doc(
            "<<<<<<< left\nleft\n=======\nright\n>>>>>>> right",
            "| 2 | l |\n| 3 | r |\n"
        )
    );
}

#[test]
fn a_missing_newline_at_the_end_never_joins_two_lines() {
    let rows = |last: &str| format!("| a | b |\n|---|---|\n| 1 | x |\n{last}");
    for (l, r) in [("| 2 | l |", "| 3 | r |\n"), ("| 2 | l |", "| 3 | r |")] {
        for (l, r) in [(l, r), (r, l)] {
            let out = gated(&rows(""), &rows(l), &rows(r)).output;
            assert!(!out.merged.contains("||"), "{}", out.merged);
            assert!(!out.merged.contains("| |"), "{}", out.merged);
        }
    }
}

#[test]
fn windows_line_ends_are_kept() {
    let base = table(&["| a | 1 |"]).replace('\n', "\r\n");
    let left = format!("{base}| b | 2 |\r\n");
    let right = format!("{base}| c | 3 |\r\n");
    assert_eq!(
        merged(&base, &left, &right),
        format!("{base}| b | 2 |\r\n| c | 3 |\r\n")
    );
}

#[test]
fn a_paragraph_name_added_at_two_places_of_a_section_conflicts() {
    let base = "# T\n\n`a`: one\n\n`b`: two\n";
    let left = "# T\n\n`n`: left\n\n`a`: one\n\n`b`: two\n\n`x`: extra\n";
    conflicts(base, left, &format!("{base}\n`n`: right\n"));
    // Another section may use the name too.
    let left = format!("# S\n\n`n`: left\n\n{base}\n`x`: extra\n");
    let right = format!("{base}\n`n`: right\n");
    assert!(merged(base, &left, &right).ends_with("`x`: extra\n\n`n`: right\n"));
}

#[test]
fn new_sections_ahead_of_a_subsection_conflict() {
    let base = "# T\n\na\n\n### Child\n\nc\n";
    let with = |new: &str| base.replace("### Child", &format!("{new}\n\n### Child"));
    conflicts(base, &with("## L\n\nl"), &with("## R\n\nr"));
    conflicts(base, &with("## L\n\nl"), &with("More about a."));
    // Sections next to it, or below it, take nothing over.
    let out = merged(base, &with("### L\n\nl"), &with("### R\n\nr"));
    assert_eq!(out, with("### L\n\nl\n\n### R\n\nr"));
}

#[test]
fn a_line_deleted_here_and_wrapped_there_does_not_come_back() {
    let base = "- **c** z\n- **d** y\n[a]: /x\n> z\n| c | z |\n";
    let left = base.replace("- **d** y\n", "");
    let right = base.replace("- **d** y\n", "<div>\n- **d** y\n");
    conflicts(base, &left, &right);
}

/// Blocks that meet in many ways: rows and items with and without names, fences
/// that open and do not close, headings, link definitions, blank lines.
fn line() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => Just(String::new()),
        2 => "\\| [a-e]?[0-3]? \\| [xyz] \\|",
        1 => Just("|---|---|".to_owned()),
        2 => "- \\*\\*[a-d]\\*\\* [xyz]",
        1 => "- [xyz]",
        1 => "  - [xyz]",
        1 => "[1-3]\\. [xyz]",
        2 => "#{1,3} [A-D]",
        1 => "`[a-c]` [xyz]",
        2 => "[xyz]",
        1 => Just("```".to_owned()),
        1 => "\\[[a-c]\\]: /[xy]",
        1 => "> [xyz]",
        1 => Just("<div>".to_owned()),
        1 => Just("---".to_owned()),
    ]
}

fn document() -> impl Strategy<Value = Vec<String>> {
    prop::collection::vec(line(), 0..14)
}

#[test]
fn one_link_label_with_two_targets_conflicts() {
    let base = "# T\n\ntext\n";
    let section = |name: &str, target: &str| {
        format!("{base}\n## {name}\n\n[ref]: {target}\n\n[{name}][ref]\n")
    };
    conflicts(base, &section("L", "/left"), &section("R", "/right"));
    conflicts(base, &section("L", "/a 'one'"), &section("R", "/a 'two'"));
    // The label is the same in any case, and one target is no disagreement.
    let upper = section("R", "/right").replace("[ref]:", "[REF]:");
    conflicts(base, &section("L", "/left"), &upper);
    let out = merged(base, &section("L", "/a"), &section("R", "/a"));
    assert_eq!(out.matches("[ref]: /a").count(), 2);
}

#[test]
fn a_link_retargeted_on_one_side_merges_with_a_new_section() {
    let base = "# T\n\n[ref]: /old\n\ntext\n";
    let left = "# T\n\n[ref]: /new\n\ntext\n\n## L\n\nl\n";
    let right = "# T\n\n[ref]: /old\n\ntext\n\n## R\n\n[r][ref]\n";
    assert!(merged(base, left, right).contains("[ref]: /new"));
}

#[test]
fn one_footnote_defined_by_both_sides_conflicts() {
    let base = "# T\n\ntext\n";
    let section = |name: &str| format!("{base}\n## {name}\n\nsee[^1]\n\n[^1]: {name} note\n");
    conflicts(base, &section("L"), &section("R"));
    let other = section("R").replace("[^1]", "[^2]");
    merged(base, &section("L"), &other);
}

#[test]
fn a_name_is_the_same_name_in_any_style() {
    let base = "- **a** 1\n- **b** 2\n";
    conflicts(
        base,
        "- `n` left\n- **a** 1\n- **b** 2\n- **x** extra\n",
        "- **a** 1\n- **b** 2\n- **n** right\n",
    );
    // Paragraphs of one section, too.
    let base = "# T\n\n**a** one\n\n**b** two\n";
    conflicts(
        base,
        "# T\n\n`n` left\n\n**a** one\n\n**b** two\n\n**x** extra\n",
        "# T\n\n**a** one\n\n**b** two\n\n**n** right\n",
    );
}

#[test]
fn an_entry_renamed_to_a_name_the_other_side_adds_conflicts() {
    conflicts(
        &table(&["| a | one |", "| b | two |"]),
        &table(&["| n | one |", "| b | two |", "| x | extra |"]),
        &table(&["| a | one |", "| b | two |", "| n | right |"]),
    );
    conflicts(
        "- **a** one\n- **b** two\n",
        "- **n** one\n- **b** two\n- **x** extra\n",
        "- **a** one\n- **b** two\n- **n** right\n",
    );
    // Renamed on one side, and its text changed on the other.
    conflicts(
        "- **a** one\n  more\n  last\n- **b** two\n",
        "- **n** one\n  more\n  last\n- **b** two\n- **x** extra\n",
        "- **a** one\n  more\n  end\n- **b** two\n- **n** right\n",
    );
    // A rename frees the old name.
    let out = merged(
        &table(&["| a | one |", "| b | two |"]),
        &table(&["| n | one |", "| b | two |", "| x | extra |"]),
        &table(&["| a | one |", "| b | two |", "| y | right |"]),
    );
    assert!(out.contains("| n | one |") && !out.contains("| a |"));
}

#[test]
fn a_name_added_twice_conflicts_under_headings_both_sides_renamed() {
    let base = "# T\n\nintro\n\n## A\n\n**a** one\n\n**b** two\n";
    let left = "# U\n\nintro\n\n## A\n\n**n** left\n\n**a** one\n\n**b** two\n\n**x** extra\n";
    let right = "# T\n\nintro\n\n## C\n\n**a** one\n\n**b** two\n\n**n** right\n";
    conflicts(base, left, right);
    // The renames alone are no disagreement.
    let out = merged(base, left, &right.replace("**n**", "**m**"));
    assert!(out.contains("# U") && out.contains("## C"));
    // Nor is a name that the section had twice before.
    let twice = |text: &str| text.replace("**a** one", "**a** one\n\n**a** again");
    let out = merged(
        &twice(base),
        &twice(left),
        &twice(&right.replace("**n**", "**m**")),
    );
    assert_eq!(out.matches("**a**").count(), 2);
}

/// Insert, delete and replace lines, so that the versions stay alike.
fn edited(base: Vec<String>) -> impl Strategy<Value = Vec<String>> {
    let edit = (
        any::<prop::sample::Index>(),
        0..2usize,
        prop::collection::vec(line(), 0..4),
    );
    prop::collection::vec(edit, 0..3).prop_map(move |edits| {
        let mut out = base.clone();
        for (at, gone, new) in edits {
            let at = at.index(out.len() + 1);
            let end = (at + gone).min(out.len());
            out.splice(at..end, new);
        }
        out
    })
}

fn versions() -> impl Strategy<Value = [String; 3]> {
    document().prop_flat_map(|base| {
        (
            Just(base.clone()),
            edited(base.clone()),
            edited(base),
            any::<bool>(),
        )
            .prop_map(|(b, l, r, newline)| {
                [b, l, r].map(|lines| lines.join("\n") + if newline { "\n" } else { "" })
            })
    })
}

fn sorted_lines(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines.sort_unstable();
    lines
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    /// The kernel admits every merge this driver calls clean, a merge the lines
    /// settle is not touched, and no conflict is added.
    #[test]
    fn every_clean_merge_is_admitted([b, l, r] in versions()) {
        let input = MergeInput { base: &b, left: &l, right: &r, path: "x.md" };
        let out = MarkdownDriver::new().merge(&input).unwrap();
        let lines = merge3(&Doc::from_str(&b), &Doc::from_str(&l), &Doc::from_str(&r));
        prop_assert!(out.conflicts.len() <= lines.conflicts.len());
        if lines.conflicts.is_empty() {
            prop_assert_eq!(&out.merged, &lines.merged.to_string());
        } else if out.conflicts.is_empty() {
            prop_assert_eq!(out.driver, "markdown");
            let gate = admitted_merge(&input).unwrap();
            prop_assert_eq!(gate.output.driver, "markdown", "{:?}", gate.verdict);
        }
    }

    /// Which lines a merge has does not depend on which side is called left. (One
    /// order can be refused: a line may join the text it is put after.)
    #[test]
    fn swapping_the_sides_changes_only_the_order([b, l, r] in versions()) {
        let one = gated(&b, &l, &r).output;
        let two = gated(&b, &r, &l).output;
        if one.conflicts.is_empty() && two.conflicts.is_empty() {
            prop_assert_eq!(sorted_lines(&one.merged), sorted_lines(&two.merged));
        }
    }

    /// Every line a side added is in a clean merge, and every line a side
    /// deleted is not, counting copies.
    #[test]
    fn no_edit_of_either_side_is_lost([b, l, r] in versions()) {
        let out = gated(&b, &l, &r).output;
        if out.driver == "markdown" && out.conflicts.is_empty() {
            let count = |text: &str, line: &str| text.lines().filter(|l| *l == line).count();
            for line in [&b, &l, &r].into_iter().flat_map(|t| t.lines()) {
                if line.trim().is_empty() {
                    continue;
                }
                let [b, l, r, m] = [&b, &l, &r, &out.merged].map(|t| count(t, line));
                // Both sides' changes add up, unless both made the same one.
                let (low, high) = ((l + r).saturating_sub(b), l.max(r));
                prop_assert!(m >= low.min(high) && m <= low.max(high), "{} {}", line, m);
            }
        }
    }
}
