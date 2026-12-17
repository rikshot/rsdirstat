//! What the server does between a scanner's events and the page, counted in instructions by
//! Callgrind. `.github/workflows/bench.yml` runs it on a pull request and on what it would merge
//! into, and fails if one of these takes noticeably more than before.
//!
//! Each benchmark returns everything it was given or made, so that freeing it, which comes after, is
//! not counted.

use std::hint::black_box;

use gungraun::prelude::*;
use rsdirstat_bench::{FOLDERS, scan_events, scanned_tree};
use rsdirstat_core::layout::{FilteredSizes, Layout, LayoutConfig, compute_layout};
use rsdirstat_core::scan::ScanEvent;
use rsdirstat_core::tree::{DirTree, FilterConfig};
use rsdirstat_protocol::{ColorMode, DEFAULT_DEPTH, LayoutPayload, MAX_DEPTH, ServerMessage};

/// The canvas of a maximized window on a big screen.
const CANVAS: (f64, f64) = (2560.0, 1300.0);

fn lay_out(
    tree: &DirTree,
    max_depth: u8,
    color_mode: ColorMode,
    filter: &FilterConfig,
    sizes: &mut FilteredSizes,
) -> Layout {
    let config = LayoutConfig {
        max_depth,
        color_mode,
        filter,
    };
    let root = tree.root_id().expect("a scanned tree has a root");
    compute_layout(tree, root, CANVAS.0, CANVAS.1, &config, sizes)
}

// A scan's events into the tree, as the relay does holding the tree's write lock, and the totals
// at the end.
#[library_benchmark]
#[bench::scan(args = (FOLDERS), setup = scan_events)]
fn apply(events: Vec<ScanEvent>) -> DirTree {
    let mut tree = DirTree::new();
    for event in black_box(events) {
        tree.apply(event);
    }
    black_box(tree)
}

// A view laid out, as for every change to it and over and over while a scan runs.
#[library_benchmark]
#[bench::by_type(args = (DEFAULT_DEPTH, ColorMode::Type), setup = unfiltered)]
#[bench::by_age(args = (DEFAULT_DEPTH, ColorMode::Age), setup = unfiltered)]
#[bench::deepest(args = (MAX_DEPTH, ColorMode::Type), setup = unfiltered)]
fn layout((tree, max_depth, color_mode): (DirTree, u8, ColorMode)) -> (Layout, DirTree) {
    let filter = FilterConfig::default();
    let layout = lay_out(
        black_box(&tree),
        max_depth,
        color_mode,
        &filter,
        &mut FilteredSizes::default(),
    );
    (black_box(layout), tree)
}

fn unfiltered(max_depth: u8, color_mode: ColorMode) -> (DirTree, u8, ColorMode) {
    (scanned_tree(FOLDERS), max_depth, color_mode)
}

// A view laid out under a filter just typed, which looks at every file of the tree.
#[library_benchmark]
#[bench::extensions(args = (&["rs", "png", "jpg"], "", 0), setup = filtered)]
#[bench::name(args = (&[], "module1", 0), setup = filtered)]
#[bench::size(args = (&[], "", 1 << 20), setup = filtered)]
fn filter((tree, filter): (DirTree, FilterConfig)) -> (Layout, FilteredSizes, DirTree, FilterConfig) {
    let mut sizes = FilteredSizes::default();
    let layout = lay_out(
        black_box(&tree),
        DEFAULT_DEPTH,
        ColorMode::Type,
        black_box(&filter),
        &mut sizes,
    );
    (black_box(layout), sizes, tree, filter)
}

fn filtered(extensions: &[&str], name_pattern: &str, min_size: u64) -> (DirTree, FilterConfig) {
    let filter = FilterConfig {
        extensions: extensions.iter().copied().map(Box::from).collect(),
        min_size,
        name_pattern: name_pattern.to_owned(),
    };
    (scanned_tree(FOLDERS), filter)
}

// A layout as it goes to the page: serialized and compressed.
#[library_benchmark]
#[bench::layout(setup = message)]
fn encode(message: ServerMessage) -> (Vec<u8>, ServerMessage) {
    (black_box(black_box(&message).encode()), message)
}

// And as the page reads it back.
#[library_benchmark]
#[bench::layout(setup = encoded)]
fn decode(bytes: Vec<u8>) -> (Option<ServerMessage>, Vec<u8>) {
    (black_box(ServerMessage::decode(black_box(&bytes))), bytes)
}

fn message() -> ServerMessage {
    let tree = scanned_tree(FOLDERS);
    let layout = lay_out(
        &tree,
        MAX_DEPTH,
        ColorMode::Type,
        &FilterConfig::default(),
        &mut FilteredSizes::default(),
    );
    ServerMessage::Layout(LayoutPayload {
        root_size: layout.size,
        dir_count: tree.nodes().len() as u32,
        scan_done: true,
        partial: false,
        scan_ms: 1_000,
        separator: '/',
        breadcrumb: tree.breadcrumb(tree.root_id().expect("a scanned tree has a root")),
        rects: layout.rects,
    })
}

fn encoded() -> Vec<u8> {
    message().encode()
}

library_benchmark_group!(name = tree, benchmarks = apply);
library_benchmark_group!(name = view, benchmarks = [layout, filter]);
library_benchmark_group!(name = wire, benchmarks = [encode, decode]);

main!(library_benchmark_groups = [tree, view, wire]);
