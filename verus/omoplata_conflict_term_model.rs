// Machine-checked model of **conflicts stored as values** (ADR-0032).
//
// Verified by the Verus binary via `cargo xtask verus verify`, NOT by plain
// `cargo` (this directory is outside the cargo workspace on purpose; see
// README.md).
//
// WHAT THIS IS. A model of `omoplata_algebra::term`: a file is a sequence of
// lines, each a line of text or a whole conflict (whose sides are files again),
// and it is written in three forms. The theorems say that none of the forms can
// confuse text with structure, in either direction:
//
//   * V1 (escaping is one-to-one): a text line survives the exchange form
//     exactly, however many escapes it already holds.   -> `v1_escape_round_trips`
//   * V2 (text is never a conflict): an escaped text line is never a marker,
//     and a file of text has no structure in any form.  -> `v2_escaped_is_no_marker`,
//                                                          `v2_text_has_no_structure`
//   * V3 (nothing is lost): reading a written file gives back the same file,
//     conflicts, bases and nesting included.            -> `v3_round_trip`,
//                                                          `v3_injective`
//   * V4 (values stay whole in a line merge): a conflict's token names that
//     same conflict for as long as the table grows.     -> `v4_token_names_its_value`,
//                                                          `v4_tokens_are_stable`
//   * V5 (the working copy is unambiguous): the chosen marker length is one no
//     text line of the file has, so every line reads back as what it was.
//                                                       -> `v5_marker_length_is_free`,
//                                                          `v5_lines_read_back`
//     Reading the same working copy again, after the text changed what length
//     would be chosen, still reads every line the same.  -> `v5_rereading_is_stable`
//   * V6 (the strict gate is exact): a file is stored as a conflict object
//     exactly when it carries a conflict, and a strict queue admits a tree
//     exactly when no file does.                        -> `v6_storage_is_canonical`,
//                                                          `v6_strict_gate_is_exact`
//
// Files are modelled as a cons list, so the recursion through a conflict's
// sides is plain structural recursion. Text is an opaque token.
//
// WHAT THIS IS NOT. The shipping code is not itself verified. Its unit and
// property tests in `crates/omoplata-algebra/src/term.rs` and
// `crates/omoplata-drivers/src/terms.rs` check the same statements on real
// text. That the line merge moves whole lines is the kernel's own conservation
// certificate (`omoplata_certificate_model.rs`), not re-proved here.
//
// No `assume`, `admit`, or `external_body` is used anywhere in this file.

use vstd::prelude::*;

verus! {

// ---- V1, V2: escaping ------------------------------------------------------

/// A line of text: how many escape characters it starts with, and the rest.
/// A negative `core` is one that looks like a marker.
struct TextLine {
    esc: nat,
    core: int,
}

spec fn is_marker(l: TextLine) -> bool {
    l.esc == 0 && l.core < 0
}

spec fn needs_escape(l: TextLine) -> bool {
    l.esc > 0 || l.core < 0
}

spec fn escape(l: TextLine) -> TextLine {
    if needs_escape(l) {
        TextLine { esc: l.esc + 1, core: l.core }
    } else {
        l
    }
}

spec fn unescape(l: TextLine) -> TextLine {
    if l.esc > 0 {
        TextLine { esc: (l.esc - 1) as nat, core: l.core }
    } else {
        l
    }
}

proof fn v1_escape_round_trips(l: TextLine)
    ensures
        unescape(escape(l)) == l,
{
}

/// So the kernel's verdict on escaped lines is a verdict on the lines: two are
/// equal escaped exactly when they are equal.
proof fn v1_escape_is_injective(a: TextLine, b: TextLine)
    ensures
        escape(a) == escape(b) <==> a == b,
{
    v1_escape_round_trips(a);
    v1_escape_round_trips(b);
}

proof fn v2_escaped_is_no_marker(l: TextLine)
    ensures
        !is_marker(escape(l)),
{
}

// ---- files and their written form ------------------------------------------

/// A file: text lines and conflicts, in order.
enum File {
    Nil,
    Text(int, Box<File>),
    Conflict {
        base: Option<Box<File>>,
        left: Box<File>,
        right: Box<File>,
        rest: Box<File>,
    },
}

/// A written line: tagged text, or one of the four kinds of structure.
enum Tok {
    Text(int),
    Open,
    Base,
    Sep,
    Close,
}

spec fn is_text(t: Tok) -> bool {
    t is Text
}

spec fn write(f: File) -> Seq<Tok>
    decreases f,
{
    match f {
        File::Nil => seq![],
        File::Text(t, rest) => seq![Tok::Text(t)] + write(*rest),
        File::Conflict { base, left, right, rest } => {
            let b = match base {
                Some(b) => seq![Tok::Base] + write(*b),
                None => seq![],
            };
            seq![Tok::Open] + (write(*left) + (b + (seq![Tok::Sep] + (write(*right) + (
            seq![Tok::Close] + write(*rest))))))
        },
    }
}

/// Read lines up to the end or the first `Base`, `Sep` or `Close` that belongs
/// to an enclosing conflict. Returns what is left. `fuel` bounds the recursion.
spec fn read(s: Seq<Tok>, fuel: nat) -> Option<(File, Seq<Tok>)>
    decreases fuel,
{
    if fuel == 0 {
        None
    } else if s.len() == 0 {
        Some((File::Nil, s))
    } else {
        let n = (fuel - 1) as nat;
        match s[0] {
            Tok::Text(t) => match read(s.skip(1), n) {
                Some((rest, s1)) => Some((File::Text(t, Box::new(rest)), s1)),
                None => None,
            },
            Tok::Open => match read(s.skip(1), n) {
                Some((left, s1)) => if s1.len() > 0 && s1[0] == Tok::Base {
                    match read(s1.skip(1), n) {
                        Some((base, s2)) => read_right(Some(Box::new(base)), left, s2, n),
                        None => None,
                    }
                } else {
                    read_right(None, left, s1, n)
                },
                None => None,
            },
            _ => Some((File::Nil, s)),
        }
    }
}

/// The part of a conflict from its separator on.
spec fn read_right(base: Option<Box<File>>, left: File, s: Seq<Tok>, fuel: nat) -> Option<
    (File, Seq<Tok>),
>
    decreases fuel, 1nat,
{
    if fuel == 0 || s.len() == 0 || s[0] != Tok::Sep {
        None
    } else {
        let n = (fuel - 1) as nat;
        match read(s.skip(1), n) {
            Some((right, s1)) => if s1.len() > 0 && s1[0] == Tok::Close {
                match read(s1.skip(1), n) {
                    Some((rest, s2)) => Some(
                        (
                            File::Conflict {
                                base,
                                left: Box::new(left),
                                right: Box::new(right),
                                rest: Box::new(rest),
                            },
                            s2,
                        ),
                    ),
                    None => None,
                }
            } else {
                None
            },
            None => None,
        }
    }
}

/// Where `read` stops: at the end, or at a line that closes a section.
spec fn stops(s: Seq<Tok>) -> bool {
    s.len() == 0 || s[0] == Tok::Base || s[0] == Tok::Sep || s[0] == Tok::Close
}

/// One step of `read_write`: a conflict from its separator on, given that its
/// right side and the lines after it read back.
proof fn read_right_write(
    base: Option<Box<File>>,
    left: File,
    right: File,
    rest: File,
    tail: Seq<Tok>,
    fuel: nat,
)
    requires
        fuel > 0,
        ({
            let from_close = seq![Tok::Close] + (write(rest) + tail);
            &&& read(write(right) + from_close, (fuel - 1) as nat) == Some((right, from_close))
            &&& read(write(rest) + tail, (fuel - 1) as nat) == Some((rest, tail))
        }),
    ensures
        ({
            let from_close = seq![Tok::Close] + (write(rest) + tail);
            read_right(base, left, seq![Tok::Sep] + (write(right) + from_close), fuel) == Some(
                (
                    File::Conflict {
                        base,
                        left: Box::new(left),
                        right: Box::new(right),
                        rest: Box::new(rest),
                    },
                    tail,
                ),
            )
        }),
{
    let from_close = seq![Tok::Close] + (write(rest) + tail);
    let from_sep = seq![Tok::Sep] + (write(right) + from_close);
    assert(from_sep[0] == Tok::Sep);
    assert(from_sep.skip(1) =~= write(right) + from_close);
    assert(from_close[0] == Tok::Close);
    assert(from_close.skip(1) =~= write(rest) + tail);
}

/// The other step: a conflict up to its separator, given that its left side and
/// its base read back.
proof fn read_open_write(base: Option<Box<File>>, left: File, from_sep: Seq<Tok>, fuel: nat)
    requires
        fuel > 0,
        from_sep.len() > 0,
        from_sep[0] == Tok::Sep,
        ({
            let n = (fuel - 1) as nat;
            match base {
                Some(b) => {
                    let from_base = seq![Tok::Base] + (write(*b) + from_sep);
                    &&& read(write(left) + from_base, n) == Some((left, from_base))
                    &&& read(write(*b) + from_sep, n) == Some((*b, from_sep))
                },
                None => read(write(left) + from_sep, n) == Some((left, from_sep)),
            }
        }),
    ensures
        ({
            let b = match base {
                Some(b) => seq![Tok::Base] + write(*b),
                None => seq![],
            };
            read(seq![Tok::Open] + (write(left) + (b + from_sep)), fuel) == read_right(
                base,
                left,
                from_sep,
                (fuel - 1) as nat,
            )
        }),
{
    match base {
        Some(b) => {
            let from_base = seq![Tok::Base] + (write(*b) + from_sep);
            let s = seq![Tok::Open] + (write(left) + from_base);
            assert((seq![Tok::Base] + write(*b)) + from_sep =~= from_base);
            assert(s[0] == Tok::Open);
            assert(s.skip(1) =~= write(left) + from_base);
            assert(from_base[0] == Tok::Base);
            assert(from_base.skip(1) =~= write(*b) + from_sep);
        },
        None => {
            let s = seq![Tok::Open] + (write(left) + from_sep);
            assert(Seq::<Tok>::empty() + from_sep =~= from_sep);
            assert(s[0] == Tok::Open);
            assert(s.skip(1) =~= write(left) + from_sep);
        },
    }
}

proof fn read_write(f: File, tail: Seq<Tok>, fuel: nat)
    requires
        stops(tail),
        fuel > 2 * write(f).len(),
    ensures
        read(write(f) + tail, fuel) == Some((f, tail)),
    decreases f,
{
    let s = write(f) + tail;
    let n = (fuel - 1) as nat;
    match f {
        File::Nil => {
            assert(s =~= tail);
        },
        File::Text(t, rest) => {
            assert(s[0] == Tok::Text(t));
            assert(s.skip(1) =~= write(*rest) + tail);
            read_write(*rest, tail, n);
        },
        File::Conflict { base, left, right, rest } => {
            let m = (n - 1) as nat;
            let from_close = seq![Tok::Close] + (write(*rest) + tail);
            let from_sep = seq![Tok::Sep] + (write(*right) + from_close);
            let b = match base {
                Some(b) => seq![Tok::Base] + write(*b),
                None => seq![],
            };
            assert(write(f).len() == 3 + write(*left).len() + b.len() + write(*right).len()
                + write(*rest).len());
            assert(s =~= seq![Tok::Open] + (write(*left) + (b + from_sep)));
            match base {
                Some(b) => {
                    read_write(*left, seq![Tok::Base] + (write(*b) + from_sep), n);
                    read_write(*b, from_sep, n);
                },
                None => read_write(*left, from_sep, n),
            }
            read_open_write(base, *left, from_sep, fuel);
            read_write(*right, from_close, m);
            read_write(*rest, tail, m);
            read_right_write(base, *left, *right, *rest, tail, n);
        },
    }
}

/// V3: a written file reads back as itself, with nothing left over.
proof fn v3_round_trip(f: File)
    ensures
        read(write(f), 2 * write(f).len() + 1) == Some((f, Seq::<Tok>::empty())),
{
    read_write(f, Seq::empty(), 2 * write(f).len() + 1);
    assert(write(f) + Seq::<Tok>::empty() =~= write(f));
}

/// So one file has one written form, and one address in the store.
proof fn v3_injective(a: File, b: File)
    requires
        write(a) == write(b),
    ensures
        a == b,
{
    v3_round_trip(a);
    v3_round_trip(b);
}

// ---- V2: files of text ------------------------------------------------------

/// How many conflicts a file carries. One inside another's side is part of it.
spec fn conflicts(f: File) -> nat
    decreases f,
{
    match f {
        File::Nil => 0,
        File::Text(_, rest) => conflicts(*rest),
        File::Conflict { rest, .. } => 1 + conflicts(*rest),
    }
}

spec fn from_text(lines: Seq<int>) -> File
    decreases lines.len(),
{
    if lines.len() == 0 {
        File::Nil
    } else {
        File::Text(lines[0], Box::new(from_text(lines.skip(1))))
    }
}

/// V2: whatever its lines are, a file made from text carries no conflict.
proof fn v2_text_carries_nothing(lines: Seq<int>)
    ensures
        conflicts(from_text(lines)) == 0,
    decreases lines.len(),
{
    if lines.len() > 0 {
        v2_text_carries_nothing(lines.skip(1));
    }
}

/// V2: a file carries no conflict exactly when its written form is all text.
proof fn v2_text_has_no_structure(f: File)
    ensures
        conflicts(f) == 0 <==> forall|i: int|
            0 <= i < write(f).len() ==> is_text(#[trigger] write(f)[i]),
    decreases f,
{
    match f {
        File::Nil => {},
        File::Text(t, rest) => {
            v2_text_has_no_structure(*rest);
            let w = write(*rest);
            assert(write(f)[0] == Tok::Text(t));
            assert forall|i: int| 0 <= i < w.len() implies w[i] == #[trigger] write(f)[i + 1] by {}
            if forall|i: int| 0 <= i < write(f).len() ==> is_text(#[trigger] write(f)[i]) {
                assert forall|i: int| 0 <= i < w.len() implies is_text(#[trigger] w[i]) by {
                    assert(is_text(write(f)[i + 1]));
                }
            }
            if conflicts(f) == 0 {
                assert forall|i: int| 0 <= i < write(f).len() implies is_text(
                    #[trigger] write(f)[i],
                ) by {
                    if i > 0 {
                        assert(is_text(w[i - 1]));
                    }
                }
            }
        },
        File::Conflict { .. } => {
            assert(write(f)[0] == Tok::Open);
            assert(!is_text(write(f)[0]));
        },
    }
}

// ---- V4: tokens for whole conflicts -----------------------------------------

/// Find `v` in the table, adding it if it is not there.
spec fn intern(table: Seq<File>, v: File) -> (Seq<File>, int) {
    if exists|i: int| 0 <= i < table.len() && table[i] == v {
        (table, choose|i: int| 0 <= i < table.len() && table[i] == v)
    } else {
        (table.push(v), table.len() as int)
    }
}

/// V4: the token given to a conflict names that conflict, whole.
proof fn v4_token_names_its_value(table: Seq<File>, v: File)
    ensures
        ({
            let (after, at) = intern(table, v);
            0 <= at < after.len() && after[at] == v
        }),
{
}

/// V4: and keeps naming it while other sides of the merge add theirs.
proof fn v4_tokens_are_stable(table: Seq<File>, v: File, at: int)
    requires
        0 <= at < table.len(),
    ensures
        intern(table, v).0.len() >= table.len(),
        intern(table, v).0[at] == table[at],
{
}

// ---- V5: the working copy ----------------------------------------------------

/// The marker lengths a file's text lines have (0: not marker-shaped).
spec fn longest(shapes: Seq<nat>) -> nat
    decreases shapes.len(),
{
    if shapes.len() == 0 {
        0
    } else {
        let rest = longest(shapes.drop_last());
        if shapes.last() > rest {
            shapes.last()
        } else {
            rest
        }
    }
}

proof fn longest_bounds(shapes: Seq<nat>, i: int)
    requires
        0 <= i < shapes.len(),
    ensures
        shapes[i] <= longest(shapes),
    decreases shapes.len(),
{
    if i < shapes.len() - 1 {
        assert(shapes.drop_last()[i] == shapes[i]);
        longest_bounds(shapes.drop_last(), i);
    }
}

spec fn free(shapes: Seq<nat>, len: nat) -> bool {
    len >= 7 && !shapes.contains(len)
}

/// V5: a length of at least seven that no text line has always exists, so the
/// search in `marker_len` ends.
proof fn v5_marker_length_is_free(shapes: Seq<nat>)
    ensures
        exists|len: nat| free(shapes, len),
{
    let len = longest(shapes) + 7;
    assert(!shapes.contains(len)) by {
        if shapes.contains(len) {
            let i = choose|i: int| 0 <= i < shapes.len() && shapes[i] == len;
            longest_bounds(shapes, i);
        }
    }
    assert(free(shapes, len));
}

/// A working-copy line: its marker length (0: none), and whether the rendering
/// put it there as a marker.
struct Rendered {
    shape: nat,
    structural: bool,
}

/// What `reread` takes a line for.
spec fn read_as_marker(l: Rendered, len: nat) -> bool {
    l.shape == len
}

/// V5: with a free length, every rendered line reads back as what it was.
proof fn v5_lines_read_back(shapes: Seq<nat>, len: nat, l: Rendered)
    requires
        free(shapes, len),
        l.structural ==> l.shape == len,
        !l.structural ==> shapes.contains(l.shape),
    ensures
        read_as_marker(l, len) == l.structural,
{
}

/// The shapes of the lines `reread` keeps as text.
spec fn kept_text(copy: Seq<nat>, len: nat) -> Seq<nat> {
    copy.filter(|shape: nat| shape != len)
}

/// What `marker_len` gives for a file read from a copy written with `len`
/// (`needed` is the length its text alone would give).
spec fn remembered(len: nat, needed: nat) -> nat {
    let written_len: Option<nat> = if needed != len { Some(len) } else { None };
    match written_len {
        Some(n) => n,
        None => needed,
    }
}

/// V5: the file read from a copy keeps that copy's marker length, and it is
/// still free. So reading the copy again takes each line for the same thing.
proof fn v5_rereading_is_stable(copy: Seq<nat>, len: nat, needed: nat)
    requires
        len >= 7,
    ensures
        free(kept_text(copy, len), len),
        remembered(len, needed) == len,
        kept_text(copy, remembered(len, needed)) == kept_text(copy, len),
{
    let text = kept_text(copy, len);
    assert(!text.contains(len)) by {
        if text.contains(len) {
            let i = choose|i: int| 0 <= i < text.len() && text[i] == len;
            copy.lemma_filter_pred(|shape: nat| shape != len, i);
        }
    }
}

// ---- V6: storage and the strict gate ------------------------------------------

/// The object a file is stored as.
enum Stored {
    Blob(Seq<Tok>),
    Conflict(Seq<Tok>),
}

spec fn store(f: File) -> Stored {
    if conflicts(f) == 0 {
        Stored::Blob(write(f))
    } else {
        Stored::Conflict(write(f))
    }
}

/// V6: the kind of the stored object is the answer to "is it conflicted", and
/// different files never share an object.
proof fn v6_storage_is_canonical(a: File, b: File)
    ensures
        store(a) is Conflict <==> conflicts(a) > 0,
        store(a) == store(b) <==> a == b,
{
    if store(a) == store(b) {
        v3_injective(a, b);
    }
}

spec fn carried(files: Seq<File>) -> nat
    decreases files.len(),
{
    if files.len() == 0 {
        0
    } else {
        carried(files.drop_last()) + conflicts(files.last())
    }
}

/// V6: a strict queue, which admits a tree whose count is zero, admits it
/// exactly when every file in it is stored as a plain blob.
proof fn v6_strict_gate_is_exact(files: Seq<File>)
    ensures
        carried(files) == 0 <==> forall|i: int|
            0 <= i < files.len() ==> store(#[trigger] files[i]) is Blob,
    decreases files.len(),
{
    if files.len() > 0 {
        let init = files.drop_last();
        v6_strict_gate_is_exact(init);
        assert forall|i: int| 0 <= i < init.len() implies init[i] == #[trigger] files[i] by {}
        if carried(files) == 0 {
            assert forall|i: int| 0 <= i < files.len() implies store(
                #[trigger] files[i],
            ) is Blob by {
                if i < init.len() {
                    assert(store(init[i]) is Blob);
                }
            }
        }
        if forall|i: int| 0 <= i < files.len() ==> store(#[trigger] files[i]) is Blob {
            assert(store(files[files.len() - 1]) is Blob);
            assert forall|i: int| 0 <= i < init.len() implies store(#[trigger] init[i]) is Blob by {
                assert(store(files[i]) is Blob);
            }
        }
    }
}

fn main() {
}

} // verus!
