//! Benchmarks a glob over a directory tree, reading one directory at a time
//! against reading several at once.
//!
//! By default the tree is made in the temporary directory: 4,000 directories
//! of ten files each, which the page cache holds after the first walk. Set
//! `DOLANG_GLOB_BENCH_TREE` to walk an existing tree instead, such as a large
//! checkout or one on a network filesystem. To time a cold cache, drop the
//! cache between runs of a single sample, since every sample after the first
//! finds it warm.
//!
//! The runtime is a current-thread one, as `dolang-shell` uses; the walk's
//! own reads still run on the blocking threads. Run with
//! `dodo cargo-bench -- -p dolang-vfs --bench glob`.

use std::path::{Path, PathBuf};

use criterion::{BenchmarkId, Criterion, SamplingMode};
use dolang_vfs::{GlobOptions, Vfs, path};
use tokio::runtime::Builder;

// The allocator `dolang` and the `dolang-vfs` agent run with
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn make_tree(root: &Path) {
    for (a, b, c) in
        (0..20).flat_map(|a| (0..20).flat_map(move |b| (0..10).map(move |c| (a, b, c))))
    {
        let dir = root.join(format!("d{a}/d{b}/d{c}"));
        std::fs::create_dir_all(&dir).unwrap();
        for file in 0..10 {
            let extension = if file < 2 { "x" } else { "y" };
            std::fs::write(dir.join(format!("f{file}.{extension}")), "").unwrap();
        }
    }
}

fn bench_glob(criterion: &mut Criterion) {
    let given = std::env::var_os("DOLANG_GLOB_BENCH_TREE").map(PathBuf::from);
    let made = given.is_none().then(|| {
        let root = std::env::temp_dir().join(format!("dolang-glob-bench-{}", std::process::id()));
        make_tree(&root);
        root
    });
    let root = given.or_else(|| made.clone()).unwrap();
    let root = path::PathBuf::from_native(root).unwrap();
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let vfs = Vfs::direct().unwrap();

    let walks = [
        // A sorted walk with a limit reads one directory at a time
        (
            "sequential",
            GlobOptions {
                limit: Some(usize::MAX),
                ..GlobOptions::default()
            },
        ),
        ("parallel", GlobOptions::default()),
        (
            "unordered",
            GlobOptions {
                unordered: true,
                ..GlobOptions::default()
            },
        ),
    ];
    for pattern in ["**/*", "**/*.x"] {
        let mut group = criterion.benchmark_group(format!("glob {pattern}"));
        // One walk takes long enough that every sample can be a few of them
        group.sampling_mode(SamplingMode::Flat);
        group.sample_size(20);
        for (name, options) in walks {
            group.bench_function(BenchmarkId::from_parameter(name), |bencher| {
                bencher.to_async(&runtime).iter(|| async {
                    vfs.glob(pattern, root.to_path(), options)
                        .await
                        .unwrap()
                        .len()
                });
            });
        }
        group.finish();
    }
    if let Some(made) = made {
        std::fs::remove_dir_all(made).unwrap();
    }
}

criterion::criterion_group!(benches, bench_glob);
criterion::criterion_main!(benches);
