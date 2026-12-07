//! Per-chunk copy profile of one track fill: `cargo run --release --example fill_bench -p catalog-core -- 100 64 7`.
//!
//! Builds a synthetic FLAC (default 100 MB) and replays the queue consumer's byte path with
//! owned chunks like the Worker's streams hand out: transfer (chunks -> `PartBuffer`) and
//! tagging (chunks -> `Tagger` -> `PartBuffer`). A counting allocator reports the bytes and
//! allocations each stage requests beyond the source's own chunk allocation (a growing `Vec`
//! counts its whole new size). The wall time is the best of several runs. Arguments: `[megabytes] [chunk KiB] [runs]`.

#![allow(
    unsafe_code,
    clippy::print_stdout,
    reason = "a counting global allocator needs unsafe, and this benchmark prints its report"
)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use catalog_core::jobs::{PartBuffer, PART_BYTES};
use catalog_core::tagger::{Tagger, Tags};

/// `storage.rs` regroups the tagged output into parts of this size.
const OUTPUT_PART_BYTES: usize = 12 * 1024 * 1024;
const INPUT_FLAC: &[u8] = include_bytes!("../src/tagger/testdata/input.flac");

struct Counting;
static BYTES: AtomicU64 = AtomicU64::new(0);
static ALLOCS: AtomicU64 = AtomicU64::new(0);

// SAFETY: forwards every call to the system allocator and only adds counters.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        BYTES.fetch_add(layout.size() as u64, Relaxed);
        ALLOCS.fetch_add(1, Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        BYTES.fetch_add(new_size as u64, Relaxed);
        ALLOCS.fetch_add(1, Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}
#[global_allocator]
static COUNTING: Counting = Counting;

fn synthetic_flac(megabytes: usize) -> Vec<u8> {
    let mut file = INPUT_FLAC.to_vec();
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    while file.len() < megabytes * 1_000_000 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        file.extend(state.to_le_bytes());
    }
    file
}

struct Measured {
    time: Duration,
    bytes: u64,
    allocs: u64,
}

/// Runs `stage` over fresh owned chunks. Chunk allocation (what the stream hands over) is
/// counted separately so it can be subtracted.
fn measure(
    runs: usize,
    file: &[u8],
    chunk: usize,
    stage: impl Fn(Vec<Vec<u8>>) -> usize,
) -> Measured {
    let mut best = Duration::MAX;
    let (mut bytes, mut allocs) = (0, 0);
    for _ in 0..runs {
        let chunks: Vec<Vec<u8>> = file.chunks(chunk).map(<[u8]>::to_vec).collect();
        let (b, a) = (BYTES.load(Relaxed), ALLOCS.load(Relaxed));
        let start = Instant::now();
        let out = stage(chunks);
        let time = start.elapsed();
        black_box(out);
        bytes = BYTES.load(Relaxed) - b;
        allocs = ALLOCS.load(Relaxed) - a;
        best = best.min(time);
    }
    Measured {
        time: best,
        bytes,
        allocs,
    }
}

fn drain(buffer: &mut PartBuffer, chunk: &[u8], sink: &mut usize) {
    for part in buffer.push(chunk) {
        *sink += black_box(part).len();
    }
}

fn row(name: &str, size: usize, m: &Measured) {
    println!(
        "{name:<34} {:>8.1} ms  {:>7.1} MB allocated ({:>4.2}x file)  {:>6} allocs",
        m.time.as_secs_f64() * 1e3,
        m.bytes as f64 / 1e6,
        m.bytes as f64 / size as f64,
        m.allocs
    );
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut next = |default: usize| args.next().and_then(|a| a.parse().ok()).unwrap_or(default);
    let (megabytes, chunk_kib, runs) = (next(100), next(64), next(5));
    let file = synthetic_flac(megabytes);
    let chunk = chunk_kib * 1024;
    println!(
        "synthetic FLAC {:.1} MB, {chunk_kib} KiB owned chunks, best of {runs}\n",
        file.len() as f64 / 1e6
    );

    row(
        "transfer: PartBuffer(6 MiB)",
        file.len(),
        &measure(runs, &file, chunk, |chunks| {
            let (mut buffer, mut sink) = (PartBuffer::new(PART_BYTES), 0);
            for c in &chunks {
                drain(&mut buffer, c, &mut sink);
            }
            sink + buffer.finish().len()
        }),
    );
    row(
        "tag, push(&chunk) [before]",
        file.len(),
        &measure(runs, &file, chunk, |chunks| {
            let mut tagger = Tagger::new(Tags::default());
            chunks
                .iter()
                .map(|c| black_box(tagger.push(c).expect("tag")).len())
                .sum()
        }),
    );
    row(
        "tag, push_owned(chunk) [after]",
        file.len(),
        &measure(runs, &file, chunk, |chunks| {
            let mut tagger = Tagger::new(Tags::default());
            chunks
                .into_iter()
                .map(|c| black_box(tagger.push_owned(c).expect("tag")).len())
                .sum()
        }),
    );
    row(
        "tag+PartBuffer(12 MiB) [before]",
        file.len(),
        &measure(runs, &file, chunk, |chunks| {
            let mut tagger = Tagger::new(Tags::default());
            let (mut buffer, mut sink) = (PartBuffer::new(OUTPUT_PART_BYTES), 0);
            for c in &chunks {
                drain(&mut buffer, &tagger.push(c).expect("tag"), &mut sink);
            }
            sink + buffer.finish().len()
        }),
    );
    row(
        "tag+PartBuffer(12 MiB) [after]",
        file.len(),
        &measure(runs, &file, chunk, |chunks| {
            let mut tagger = Tagger::new(Tags::default());
            let (mut buffer, mut sink) = (PartBuffer::new(OUTPUT_PART_BYTES), 0);
            for c in chunks {
                drain(&mut buffer, &tagger.push_owned(c).expect("tag"), &mut sink);
            }
            sink + buffer.finish().len()
        }),
    );
}
