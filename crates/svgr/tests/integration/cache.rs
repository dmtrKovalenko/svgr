//! Frames of a video share one `SvgrCache`. Each has to look like it does without a cache.

use std::path::{Path, PathBuf};

use svgr::{tiny_skia, PixmapPool, SvgrCache};
use usvgr::svgtree::{
    AId, Attribute, EId, NestedNodeData, NestedNodeKind, NestedSvgDocument, StringStorage,
    SvgAttributeValue,
};

use crate::{GLOBAL_FONTDB, GLOBAL_IMAGE_DATA, GLOBAL_SUB_SVGS};

const SIZE: u32 = 100;

fn options(path: &Path) -> usvgr::Options<'static> {
    usvgr::Options {
        resources_dir: path.parent().map(Path::to_owned),
        image_data: Some(&GLOBAL_IMAGE_DATA),
        sub_svg_data: Some(&GLOBAL_SUB_SVGS),
        ..Default::default()
    }
}

fn draw(tree: &usvgr::Tree, size: u32, cache: &mut SvgrCache) -> tiny_skia::Pixmap {
    let mut pixmap = tiny_skia::Pixmap::new(size, size).unwrap();
    let ctx = svgr::Context::new_from_pixmap(&pixmap);
    let scale = size as f32 / tree.size().width().max(tree.size().height());
    svgr::render(
        tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
        cache,
        &PixmapPool::new(),
        &ctx,
    );
    pixmap
}

/// Pixels that are visibly different. A cached blur can be moved by a part of a pixel.
fn difference(a: &tiny_skia::Pixmap, b: &tiny_skia::Pixmap) -> usize {
    let pixels = a.data().chunks_exact(4).zip(b.data().chunks_exact(4));
    pixels
        .filter(|(a, b)| a.iter().zip(*b).any(|(a, b)| a.abs_diff(*b) > 8))
        .count()
}

/// Copies of `svg` with one attribute value changed in each.
fn mutations(svg: &str) -> Vec<String> {
    const WORDS: &[(&str, &str)] = &[
        ("userSpaceOnUse", "objectBoundingBox"),
        ("saturate", "hueRotate"),
        ("hueRotate", "saturate"),
        ("linearRGB", "sRGB"),
        ("reflect", "repeat"),
        ("repeat", "reflect"),
        ("green", "blue"),
        ("red", "blue"),
        ("white", "gray"),
        ("black", "gray"),
        ("luminance", "alpha"),
        ("round", "bevel"),
        ("multiply", "screen"),
        ("evenodd", "nonzero"),
    ];

    let Ok(document) = usvgr::roxmltree::Document::parse(svg) else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for node in document.descendants().filter(|n| n.is_element()) {
        for attribute in node.attributes() {
            // The size of the document changes the scale of everything.
            if attribute.name() == "id" || node == document.root_element() {
                continue;
            }
            let range = attribute.range_value();
            let value = &svg[range.clone()];
            let mut replace = |at: std::ops::Range<usize>, with: &str| {
                let start = range.start + at.start;
                let end = range.start + at.end;
                result.push(format!("{}{with}{}", &svg[..start], &svg[end..]));
            };

            for (from, to) in WORDS {
                if let Some(at) = value.find(from) {
                    replace(at..at + from.len(), to);
                }
            }
            if attribute.name() == "href" || value.contains('#') {
                continue;
            }
            // The first number.
            if let Some(start) = value.find(|c: char| c.is_ascii_digit()) {
                let len = value[start..]
                    .find(|c: char| !c.is_ascii_digit() && c != '.')
                    .unwrap_or(value.len() - start);
                if let Ok(number) = value[start..start + len].parse::<f32>() {
                    let changed = if number == 0.0 { 0.3 } else { number * 0.7 };
                    replace(start..start + len, &changed.to_string());
                }
            }
        }
    }
    result
}

fn svg_files(dir: &Path, files: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            svg_files(&path, files);
        } else if path.extension().is_some_and(|e| e == "svg") {
            files.push(path);
        }
    }
}

/// Changes one attribute of every test SVG at a time, like an animation does. The changed
/// attribute has to be a part of every cache key that depends on it, so a new attribute needs
/// no test of its own here.
fn check_mutations(dir: &str) {
    let mut files = Vec::new();
    svg_files(&Path::new("tests/tests").join(dir), &mut files);

    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    let chunk = files.len().div_ceil(threads);
    let failures: Vec<String> = std::thread::scope(|scope| {
        let workers: Vec<_> = files
            .chunks(chunk)
            .map(|files| scope.spawn(|| files.iter().flat_map(|f| check_file(f)).collect()))
            .collect();
        workers
            .into_iter()
            .flat_map(|w| -> Vec<String> { w.join().unwrap() })
            .collect()
    });
    assert!(
        failures.is_empty(),
        "{} stale frames:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

fn check_file(path: &Path) -> Vec<String> {
    let Ok(svg) = std::fs::read_to_string(path) else {
        return Vec::new(); // a test of invalid UTF-8
    };
    // Loads the embedded SVGs, which needs the fonts as well, so do it before the lock.
    let options = options(path);
    let parse = |svg: &str| {
        let db = GLOBAL_FONTDB.lock().unwrap();
        usvgr::Tree::from_str(svg, &options, &db).ok()
    };
    let Some(original) = parse(&svg) else {
        return Vec::new();
    };

    let mut failures = Vec::new();
    let mut cache = SvgrCache::new(64);
    // Large layers are cached when they are drawn for the second time.
    draw(&original, SIZE, &mut cache);
    draw(&original, SIZE, &mut cache);
    for mutation in mutations(&svg) {
        let Some(tree) = parse(&mutation) else {
            continue;
        };
        let pixels = difference(
            &draw(&tree, SIZE, &mut cache),
            &draw(&tree, SIZE, &mut SvgrCache::none()),
        );
        if pixels > 0 {
            let line = svg.lines().zip(mutation.lines()).find(|(a, b)| a != b);
            let line = line.map_or("", |(_, line)| line.trim());
            failures.push(format!("{}: {pixels} pixels: {line}", path.display()));
        }
    }
    failures
}

#[test]
fn mutated_filters() {
    check_mutations("filters");
}

#[test]
fn mutated_masking() {
    check_mutations("masking");
}

#[test]
fn mutated_paint_servers() {
    check_mutations("paint-servers");
}

#[test]
fn mutated_painting() {
    check_mutations("painting");
}

#[test]
fn mutated_shapes() {
    check_mutations("shapes");
}

#[test]
fn mutated_structure() {
    check_mutations("structure");
}

#[test]
fn mutated_text() {
    check_mutations("text");
}

fn element(
    tag_name: EId,
    attrs: &[(AId, &str)],
    children: Vec<NestedNodeData<'static>>,
    static_hash: Option<u64>,
) -> NestedNodeData<'static> {
    let attrs = attrs.iter().map(|(name, value)| Attribute {
        name: *name,
        value: SvgAttributeValue::StringStorage(StringStorage::Owned((*value).into())),
    });
    NestedNodeData {
        kind: NestedNodeKind::Element { tag_name },
        attrs: attrs.collect(),
        children: children.into_iter().map(Some).collect(),
        static_hash,
    }
}

/// A group from `svgr!` without any `{}` in it, so it has the same `static_hash` in every
/// frame, whatever it inherits from the parent.
fn card(hash: u64) -> NestedNodeData<'static> {
    let rect = |x| {
        let attrs = [(AId::X, x), (AId::Width, "40"), (AId::Height, "40")];
        element(EId::Rect, &attrs, vec![], None)
    };
    let children = vec![rect("5"), rect("30")];
    element(EId::G, &[(AId::Opacity, "0.9")], children, Some(hash))
}

fn frame(children: Vec<NestedNodeData<'static>>) -> usvgr::Tree {
    let size = [(AId::Width, "100"), (AId::Height, "100")];
    let svg = element(EId::Svg, &size, children, None);
    let document = NestedSvgDocument::from_nodes(vec![Some(svg)]);
    let db = usvgr::fontdb::Database::new();
    usvgr::Tree::from_nested_svgtree(&document, &usvgr::Options::default(), &db).unwrap()
}

#[test]
fn static_group_follows_its_parent() {
    for (name, values) in [
        (AId::Fill, ["red", "green", "blue"]),
        (AId::Stroke, ["red", "green", "blue"]),
        (
            AId::Transform,
            ["scale(1)", "scale(1.5)", "translate(-20.5 3)"],
        ),
        (AId::Opacity, ["1", "0.5", "0.2"]),
    ] {
        let mut cache = SvgrCache::new(20);
        // Twice, so changed content is cached as well.
        for value in values.into_iter().chain(values) {
            let tree = frame(vec![element(EId::G, &[(name, value)], vec![card(1)], None)]);
            for _ in 0..3 {
                let expected = draw(&tree, 100, &mut SvgrCache::none());
                let actual = draw(&tree, 100, &mut cache);
                assert_eq!(difference(&actual, &expected), 0, "{name:?}={value}");
            }
        }
    }
}

#[test]
fn static_group_is_reused_at_other_whole_pixels() {
    let at = |x| element(EId::G, &[(AId::Transform, x)], vec![card(1)], None);
    let tree = frame(vec![at("translate(0)"), at("translate(10 20)")]);
    let mut cache = SvgrCache::new(20);
    draw(&tree, 100, &mut cache);
    assert_eq!(cache.static_cache_len(), 1);
}

#[test]
fn static_groups_over_the_memory_limit_are_drawn() {
    // 64 MB hold four of these layers.
    let tree = frame(
        (0..8)
            .map(|i| {
                let y = (i * 12).to_string();
                let attrs = [(AId::Y, &*y), (AId::Width, "100"), (AId::Height, "9")];
                // Spans the canvas, so the layer is as large as the canvas.
                let corners = [(AId::Width, "100"), (AId::Height, "100")];
                let clear = [corners[0], corners[1], (AId::FillOpacity, "0.02")];
                let children = vec![
                    element(EId::Rect, &clear, vec![], None),
                    element(EId::Rect, &attrs, vec![], None),
                ];
                element(EId::G, &[(AId::Opacity, "0.9")], children, Some(i))
            })
            .collect(),
    );
    let expected = draw(&tree, 2000, &mut SvgrCache::none());
    let mut cache = SvgrCache::new(20);
    for _ in 0..3 {
        assert_eq!(difference(&draw(&tree, 2000, &mut cache), &expected), 0);
        assert!(cache.static_cache_bytes() <= 64 * 1024 * 1024);
    }
}
