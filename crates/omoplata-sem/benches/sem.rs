//! Criterion benchmarks for the semantic layer's hot paths (ADR-0021).
//!
//! `omo dup` is dominated by the O(n²) pairwise cosine in [`find_duplicates`]
//! and by per-definition embedding; both are measured over this repository's
//! own Rust sources so the corpus is realistic and needs no network.

use std::hint::black_box;
use std::path::Path;

use criterion::{criterion_group, criterion_main, BatchSize, Criterion};
use omoplata_sem::{cosine, embed_definitions, find_duplicates, Embedder, HashingEmbedder};

/// Every `crates/*/src/*.rs` file in the workspace, as `(path, source)`.
fn corpus_sources() -> Vec<String> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for krate in std::fs::read_dir(&crates).expect("crates dir") {
        let src = krate.expect("crate entry").path().join("src");
        let Ok(entries) = std::fs::read_dir(&src) else {
            continue;
        };
        for f in entries {
            let p = f.expect("src entry").path();
            if p.extension().is_some_and(|e| e == "rs") {
                files.push(p);
            }
        }
    }
    files.sort();
    files
        .iter()
        .map(|p| std::fs::read_to_string(p).expect("read source"))
        .collect()
}

fn benches(c: &mut Criterion) {
    let embedder = HashingEmbedder::default();
    let sources = corpus_sources();
    let corpus: Vec<_> = sources
        .iter()
        .flat_map(|s| embed_definitions(&embedder, s).expect("embed"))
        .collect();

    let a = embedder.embed("fn merge3(base: &str, left: &str, right: &str) -> String");
    let b = embedder.embed("fn merge_three(base: &str, ours: &str, theirs: &str) -> String");
    c.bench_function("cosine/256", |bench| {
        bench.iter(|| cosine(black_box(&a), black_box(&b)));
    });

    let mut g = c.benchmark_group("find_duplicates");
    g.sample_size(20);
    // Stable id (not the def count) so baselines compare across source edits.
    g.bench_function("repo-sources", |bench| {
        bench.iter(|| find_duplicates(black_box(&corpus), 0.85));
    });
    g.finish();

    let biggest = sources
        .iter()
        .max_by_key(|s| s.len())
        .expect("non-empty corpus");
    let mut g = c.benchmark_group("embed_definitions");
    g.sample_size(20);
    g.bench_function("largest-source-file", |bench| {
        bench.iter_batched(
            || biggest.as_str(),
            |s| embed_definitions(&embedder, black_box(s)),
            BatchSize::SmallInput,
        );
    });
    g.finish();
}

criterion_group!(sem, benches);
criterion_main!(sem);
