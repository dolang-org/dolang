//! Benchmarks copying and removing a directory tree.
//!
//! By default the tree is made in the temporary directory: 4,000 directories
//! of ten small files each. Set `DOLANG_TREE_BENCH_TREE` to copy an existing
//! tree instead, and `DOLANG_TREE_BENCH_DIR` to make the copies somewhere
//! other than the temporary directory, such as on a network filesystem.
//!
//! The runtime is a current-thread one, as `dolang-shell` uses; a walk's
//! own system calls still run on the blocking threads. Run with
//! `dodo cargo-bench -- -p dolang-vfs --bench tree`.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use criterion::{BatchSize, Criterion, SamplingMode};
use dolang_vfs::{CopyOptions, RemoveOptions, Vfs, metadata::Stop, path};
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
            std::fs::write(dir.join(format!("f{file}")), "contents\n").unwrap();
        }
    }
}

/// A copy of the tree, removed when dropped if it is still there.
struct Copied(PathBuf);

impl Copied {
    fn typed(&self) -> path::PathBuf {
        path::PathBuf::from_native(self.0.clone()).unwrap()
    }
}

impl Drop for Copied {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn bench_tree(criterion: &mut Criterion) {
    let scratch = std::env::var_os("DOLANG_TREE_BENCH_DIR")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join(format!("dolang-tree-bench-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).unwrap();
    let source = std::env::var_os("DOLANG_TREE_BENCH_TREE").map_or_else(
        || {
            let root = scratch.join("source");
            make_tree(&root);
            root
        },
        PathBuf::from,
    );
    let source = path::PathBuf::from_native(source).unwrap();
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let vfs = Vfs::direct().unwrap();
    let count = AtomicUsize::new(0);
    let fresh = || Copied(scratch.join(format!("copy{}", count.fetch_add(1, Ordering::Relaxed))));

    let mut group = criterion.benchmark_group("tree");
    // One walk takes long enough that every sample can be one of them
    group.sampling_mode(SamplingMode::Flat);
    group.sample_size(10);
    group.measurement_time(Duration::from_secs(30));
    let copy = |copy: &Copied| {
        let to = copy.typed();
        let copying = vfs.copy(
            source.to_path(),
            to.to_path(),
            CopyOptions::new().with_all(true),
        );
        runtime.block_on(copying).unwrap();
    };
    group.bench_function("copy", |bencher| {
        bencher.iter_batched(
            fresh,
            |made| {
                copy(&made);
                made
            },
            BatchSize::PerIteration,
        );
    });
    group.bench_function("remove", |bencher| {
        bencher.iter_batched(
            || {
                let made = fresh();
                copy(&made);
                made
            },
            |made| {
                let path = made.typed();
                let removing = vfs.remove(
                    path.to_path(),
                    RemoveOptions::new().with_all(true).with_stop(Stop::Mount),
                );
                runtime.block_on(removing).unwrap();
                made
            },
            BatchSize::PerIteration,
        );
    });
    group.finish();
    std::fs::remove_dir_all(scratch).unwrap();
}

criterion::criterion_group!(benches, bench_tree);
criterion::criterion_main!(benches);
