// Machine-checked model of file kinds in trees (ADR-0031).
//
// This file is verified by the Verus binary (see `cargo xtask verus verify`), NOT by
// plain `cargo`; like the other models it lives outside the cargo workspace.
//
// A tree entry is a plain file, an executable file, a symlink or a subtree.
// Trees written before ADR-0031 recorded the first three all as plain, and some
// filesystems still cannot tell them apart. This model proves that a kind is
// neither lost nor invented on the way through omo:
//
//   X1  the kind words and the git modes each read back as the kind that was
//       written, and a tree of plain files and subtrees is encoded exactly as
//       before ADR-0031 -> `x1_*`
//   X2  merging a file both sides changed keeps every one-sided change, to the
//       executable bit and to the content, whichever side made it -> `x2_*`
//   X3  the executable bit always merges: no input needs a driver or a
//       conflict, and swapping the sides changes nothing -> `x3_*`
//   X4  a scan right after a checkout records the kind the tree has, on every
//       filesystem; a filesystem that shows kinds is always believed -> `x4_*`
//   X5  the bridge gives a file the git mode of its kind; only where a parent's
//       record lost the mode does a still-plain file keep the parent's mode
//       -> `x5_*`
//   X6  restoring kinds from a fresh import repairs exactly the files whose kind
//       was lost: a file that was recorded properly, or was given a kind since,
//       is left alone -> `x6_*`
//
// Contents, words and modes are opaque ints. Merging text is not modelled: a
// file whose content both sides changed goes to the driver (`None`).
//
// The shipping functions (`omoplata_store::EntryKind`,
// `omoplata_work::file_kind::recorded_kind`, `tree_merge::{merge_file,
// restore_kinds}` in the CLI, and `omoplata_git::write_git_tree_from`) are not
// themselves verified; their unit tests check the same properties. No `assume`,
// `admit`, or `external_body` appears in this file.

use vstd::prelude::*;

verus! {

#[derive(PartialEq, Eq, Structural)]
pub enum Kind {
    Plain,
    Exec,
    Link,
    Dir,
}

pub open spec fn is_file(k: Kind) -> bool { k != Kind::Dir }

// ===== X1 encodings =======================================================

/// The word a kind is written as. `0` and `1` stand for `blob` and `tree`, the
/// only words before ADR-0031.
pub open spec fn word(k: Kind) -> int {
    match k { Kind::Plain => 0, Kind::Dir => 1, Kind::Exec => 2, Kind::Link => 3 }
}

pub open spec fn parse(w: int) -> Option<Kind> {
    if w == 0 { Some(Kind::Plain) }
    else if w == 1 { Some(Kind::Dir) }
    else if w == 2 { Some(Kind::Exec) }
    else if w == 3 { Some(Kind::Link) }
    else { None }
}

/// The encoding before ADR-0031: a directory or not.
pub open spec fn old_word(is_dir: bool) -> int { if is_dir { 1 } else { 0 } }

pub open spec fn mode(k: Kind) -> int {
    match k { Kind::Plain => 100644, Kind::Exec => 100755, Kind::Link => 120000, Kind::Dir => 40000 }
}

pub open spec fn kind_of_mode(m: int) -> Option<Kind> {
    if m == 40000 { Some(Kind::Dir) }
    else if m == 100644 { Some(Kind::Plain) }
    else if m == 100755 { Some(Kind::Exec) }
    else if m == 120000 { Some(Kind::Link) }
    else { None }
}

pub proof fn x1_round_trips(k: Kind)
    ensures parse(word(k)) == Some(k), kind_of_mode(mode(k)) == Some(k),
{
}

pub proof fn x1_injective(a: Kind, b: Kind)
    ensures word(a) == word(b) ==> a == b, mode(a) == mode(b) ==> a == b,
{
}

pub proof fn x1_unknown_words_are_refused(w: int)
    ensures parse(w).is_some() ==> word(parse(w).unwrap()) == w,
{
}

/// An entry is a kind and a content id; a tree is its sequence of entries.
pub open spec fn encode(t: Seq<(Kind, int)>) -> Seq<(int, int)> {
    t.map_values(|e: (Kind, int)| (word(e.0), e.1))
}

pub open spec fn old_encode(t: Seq<(Kind, int)>) -> Seq<(int, int)> {
    t.map_values(|e: (Kind, int)| (old_word(e.0 == Kind::Dir), e.1))
}

pub proof fn x1_old_trees_keep_their_bytes(t: Seq<(Kind, int)>)
    requires forall|i: int| 0 <= i < t.len() ==>
        (#[trigger] t[i]).0 == Kind::Plain || t[i].0 == Kind::Dir,
    ensures encode(t) == old_encode(t),
{
    assert(encode(t) =~= old_encode(t));
}

// ===== X2, X3 merging =====================================================

/// `merge_bit`: a side that differs from the base wins.
pub open spec fn merge_bit(b: bool, o: bool, t: bool) -> bool {
    if o == b { t } else { o }
}

/// `trivial_merge` on content; `None` goes to the driver.
pub open spec fn merge_content(b: int, o: int, t: int) -> Option<int> {
    if o == t || t == b { Some(o) } else if o == b { Some(t) } else { None }
}

pub struct File {
    pub bit: bool,
    pub content: int,
}

/// `merge_file`: the merged bit, and the merged content if no driver is needed.
pub open spec fn merge_file(b: File, o: File, t: File) -> (bool, Option<int>) {
    (merge_bit(b.bit, o.bit, t.bit), merge_content(b.content, o.content, t.content))
}

pub proof fn x2_one_sided_changes_survive(b: File, o: File, t: File)
    ensures
        o.bit != b.bit ==> merge_file(b, o, t).0 == o.bit,
        t.bit != b.bit ==> merge_file(b, o, t).0 == t.bit,
        o.content == b.content ==> merge_file(b, o, t).1 == Some(t.content),
        t.content == b.content ==> merge_file(b, o, t).1 == Some(o.content),
{
}

/// The case that used to lose the bit: `chmod +x` on one side, an edit on the
/// other.
pub proof fn x2_chmod_meets_edit(c: int, edited: int)
    ensures ({
        let base = File { bit: false, content: c };
        let chmod = File { bit: true, content: c };
        let edit = File { bit: false, content: edited };
        &&& merge_file(base, chmod, edit) == (true, Some(edited))
        &&& merge_file(base, edit, chmod) == (true, Some(edited))
    }),
{
}

pub proof fn x3_bit_always_merges(b: bool, o: bool, t: bool)
    ensures
        merge_bit(b, o, t) == merge_bit(b, t, o),
        merge_bit(b, o, t) == o || merge_bit(b, o, t) == t,
        o == t ==> merge_bit(b, o, t) == o,
        merge_bit(b, o, t) != b <==> (o != b || t != b),
{
}

// ===== X4 scan and checkout ===============================================

/// What a filesystem can represent.
pub struct Fs {
    pub bits: bool,
    pub links: bool,
}

/// What a scan sees at a path: a symlink, or a file whose bit may be unknown.
pub enum Seen {
    Link,
    File { shown: Option<bool> },
}

/// A checkout of a file of kind `k`, as the next scan sees it.
pub open spec fn checkout(fs: Fs, k: Kind) -> Seen {
    if k == Kind::Link && fs.links {
        Seen::Link
    } else {
        Seen::File { shown: if fs.bits { Some(k == Kind::Exec) } else { None } }
    }
}

/// `KindReader::read` with `recorded_kind`.
pub open spec fn scan(fs: Fs, seen: Seen, previous: Option<Kind>) -> Kind {
    match seen {
        Seen::Link => Kind::Link,
        Seen::File { shown } => {
            if !fs.links && previous == Some(Kind::Link) {
                Kind::Link
            } else {
                let on = match shown {
                    Some(bit) => bit,
                    None => previous == Some(Kind::Exec),
                };
                if on { Kind::Exec } else { Kind::Plain }
            }
        }
    }
}

pub proof fn x4_scan_after_checkout_is_clean(fs: Fs, k: Kind)
    requires is_file(k),
    ensures scan(fs, checkout(fs, k), Some(k)) == k,
{
}

pub proof fn x4_a_capable_filesystem_is_believed(k: Kind, previous: Option<Kind>)
    requires is_file(k),
    ensures ({
        let fs = Fs { bits: true, links: true };
        scan(fs, checkout(fs, k), previous) == k
    }),
{
}

// ===== X5 the bridge ======================================================

/// What an omo before ADR-0031 recorded for a file of kind `k`.
pub open spec fn old_record(k: Kind) -> Kind {
    if k == Kind::Dir { Kind::Dir } else { Kind::Plain }
}

/// `ParentDir::lost_mode`: git has a mode that the record does not show.
pub open spec fn lost(parent_mode: int, recorded: Kind) -> bool {
    parent_mode != mode(Kind::Plain) && recorded == Kind::Plain
}

/// The mode the bridge writes over one parent that has the file.
pub open spec fn bridged_mode(now: Kind, parent_mode: int, recorded: Kind) -> int {
    if now == Kind::Plain && lost(parent_mode, recorded) { parent_mode } else { mode(now) }
}

/// Over a parent recorded properly, the mode is the kind's, so a `chmod -x` made
/// in omo reaches git.
pub proof fn x5_faithful_parent(now: Kind, was: Kind)
    requires is_file(now), is_file(was),
    ensures bridged_mode(now, mode(was), was) == mode(now),
{
}

/// Over a parent an old omo recorded, an untouched file keeps its git mode and a
/// file given a kind since gets that kind's.
pub proof fn x5_old_parent(now: Kind, was: Kind)
    requires is_file(now), is_file(was),
    ensures
        bridged_mode(old_record(was), mode(was), old_record(was)) == mode(was),
        now != Kind::Plain ==> bridged_mode(now, mode(was), old_record(was)) == mode(now),
{
}

/// Bridging is stable: the state just written is a faithful record of git, or
/// repeats the same loss, so the next run writes the same mode again.
pub proof fn x5_stable(now: Kind, was: Kind, recorded: Kind)
    requires
        is_file(now), is_file(was),
        recorded == was || recorded == old_record(was),
    ensures ({
        let written = bridged_mode(now, mode(was), recorded);
        bridged_mode(now, written, now) == written
    }),
{
}

// ===== X6 restoring kinds =================================================

/// `restore_kinds` for one path.
pub open spec fn restore(now: Kind, recorded: Kind, truth: Kind) -> Kind {
    if recorded == Kind::Plain && now == Kind::Plain { truth } else { now }
}

pub proof fn x6_repairs_what_was_lost(truth: Kind)
    requires is_file(truth),
    ensures restore(old_record(truth), old_record(truth), truth) == truth,
{
}

pub proof fn x6_leaves_the_rest_alone(now: Kind, truth: Kind, recorded: Kind)
    ensures
        // recorded properly: whatever trunk says now was meant
        recorded == truth ==> restore(now, recorded, truth) == now,
        // given a kind since: keep it
        now != Kind::Plain ==> restore(now, recorded, truth) == now,
{
}

/// The merge that needed it: trunk came from an old import and nobody in omo
/// touched the file, so whatever git did to the bit since is the result.
pub proof fn x6_merge_takes_gits_change(truth: bool, git_now: bool)
    ensures ({
        let k = if truth { Kind::Exec } else { Kind::Plain };
        let ours = restore(old_record(k), old_record(k), k) == Kind::Exec;
        merge_bit(truth, ours, git_now) == git_now
    }),
{
}

/// Without the restore, the lost bit reads as a `chmod -x` and wins.
pub proof fn x6_unrestored_merge_would_lose_the_bit()
    ensures ({
        let ours = old_record(Kind::Exec) == Kind::Exec;
        merge_bit(true, ours, true) == false
    }),
{
}

fn main() {}

} // verus!
