//! Criterion benchmarks for the Tier-2 merge drivers and the kernel admission
//! gate (ADR-0021), on a large real Rust file from this repository.
//!
//! Left adds a definition at the top and right one at the bottom, so the merge
//! is clean and exercises the full structural path plus certificate checking.

use std::hint::black_box;

use criterion::{criterion_group, criterion_main, Criterion};
use omoplata_drivers::{admitted_merge, LineDriver, MergeDriver, MergeInput, RustStructuralDriver};

const BASE: &str = include_str!("../../omoplata-work/src/queue.rs");

fn benches(c: &mut Criterion) {
    let left = format!("fn bench_left_added() -> u32 {{\n    1\n}}\n\n{BASE}");
    let right = format!("{BASE}\nfn bench_right_added() -> u32 {{\n    2\n}}\n");
    let rs = MergeInput {
        base: BASE,
        left: &left,
        right: &right,
        path: "queue.rs",
    };
    let txt = MergeInput {
        path: "queue.txt",
        ..rs
    };

    let mut g = c.benchmark_group("merge");
    g.sample_size(30);
    g.bench_function("rust-structural", |b| {
        b.iter(|| RustStructuralDriver.merge(black_box(&rs)).expect("merge"));
    });
    g.bench_function("line", |b| {
        b.iter(|| LineDriver.merge(black_box(&txt)).expect("merge"));
    });
    g.bench_function("admitted-rust", |b| {
        b.iter(|| admitted_merge(black_box(&rs)).expect("admit"));
    });
    g.finish();
}

criterion_group!(drivers, benches);
criterion_main!(drivers);
