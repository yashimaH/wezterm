#![cfg(test)]

use super::*;
use crate::hyperlink::{Hyperlink, Rule};
use crate::line::clusterline::ClusteredLine;
use crate::SEQ_ZERO;
use alloc::sync::Arc;
use k9::assert_equal as assert_eq;
use wezterm_cell::{Cell, CellAttributes};

/// There are 4 double-wide graphemes that occupy 2 cells each.
/// When we join the lines, we must preserve the invisible blank
/// that is part of the grapheme otherwise our metrics will be
/// wrong.
/// <https://github.com/wezterm/wezterm/issues/2568>
#[test]
fn append_line() {
    let mut line1: Line = "0123456789".into();
    let line2: Line = "グループaa".into();

    line1.append_line(line2, SEQ_ZERO);

    assert_eq!(line1.len(), 20);
}

#[test]
fn hyperlinks() {
    let text = "❤ 😍🤢 http://example.com \u{1f468}\u{1f3fe}\u{200d}\u{1f9b0} http://example.com";

    let rules = vec![
        Rule::new(r"\b\w+://(?:[\w.-]+)\.[a-z]{2,15}\S*\b", "$0").unwrap(),
        Rule::new(r"\b\w+@[\w-]+(\.[\w-]+)+\b", "mailto:$0").unwrap(),
    ];

    let hyperlink = Arc::new(Hyperlink::new_implicit("http://example.com"));
    let hyperlink_attr = CellAttributes::default()
        .set_hyperlink(Some(hyperlink.clone()))
        .clone();

    let mut line: Line = text.into();
    line.scan_and_create_hyperlinks(&rules);
    assert!(line.has_hyperlink());
    assert_eq!(
        line.coerce_vec_storage().to_vec(),
        vec![
            Cell::new_grapheme("❤", CellAttributes::default(), None),
            Cell::new(' ', CellAttributes::default()), // double width spacer
            Cell::new_grapheme("😍", CellAttributes::default(), None),
            Cell::new(' ', CellAttributes::default()), // double width spacer
            Cell::new_grapheme("🤢", CellAttributes::default(), None),
            Cell::new(' ', CellAttributes::default()), // double width spacer
            Cell::new(' ', CellAttributes::default()),
            Cell::new('h', hyperlink_attr.clone()),
            Cell::new('t', hyperlink_attr.clone()),
            Cell::new('t', hyperlink_attr.clone()),
            Cell::new('p', hyperlink_attr.clone()),
            Cell::new(':', hyperlink_attr.clone()),
            Cell::new('/', hyperlink_attr.clone()),
            Cell::new('/', hyperlink_attr.clone()),
            Cell::new('e', hyperlink_attr.clone()),
            Cell::new('x', hyperlink_attr.clone()),
            Cell::new('a', hyperlink_attr.clone()),
            Cell::new('m', hyperlink_attr.clone()),
            Cell::new('p', hyperlink_attr.clone()),
            Cell::new('l', hyperlink_attr.clone()),
            Cell::new('e', hyperlink_attr.clone()),
            Cell::new('.', hyperlink_attr.clone()),
            Cell::new('c', hyperlink_attr.clone()),
            Cell::new('o', hyperlink_attr.clone()),
            Cell::new('m', hyperlink_attr.clone()),
            Cell::new(' ', CellAttributes::default()),
            Cell::new_grapheme(
                // man: dark skin tone, red hair ZWJ emoji grapheme
                "\u{1f468}\u{1f3fe}\u{200d}\u{1f9b0}",
                CellAttributes::default(),
                None,
            ),
            Cell::new(' ', CellAttributes::default()), // double width spacer
            Cell::new(' ', CellAttributes::default()),
            Cell::new('h', hyperlink_attr.clone()),
            Cell::new('t', hyperlink_attr.clone()),
            Cell::new('t', hyperlink_attr.clone()),
            Cell::new('p', hyperlink_attr.clone()),
            Cell::new(':', hyperlink_attr.clone()),
            Cell::new('/', hyperlink_attr.clone()),
            Cell::new('/', hyperlink_attr.clone()),
            Cell::new('e', hyperlink_attr.clone()),
            Cell::new('x', hyperlink_attr.clone()),
            Cell::new('a', hyperlink_attr.clone()),
            Cell::new('m', hyperlink_attr.clone()),
            Cell::new('p', hyperlink_attr.clone()),
            Cell::new('l', hyperlink_attr.clone()),
            Cell::new('e', hyperlink_attr.clone()),
            Cell::new('.', hyperlink_attr.clone()),
            Cell::new('c', hyperlink_attr.clone()),
            Cell::new('o', hyperlink_attr.clone()),
            Cell::new('m', hyperlink_attr.clone()),
        ]
    );
}

#[test]
fn double_click_range_bounds() {
    let line: Line = "hello".into();
    let r = line.compute_double_click_range(200, |_| true);
    assert_eq!(r, DoubleClickRange::Range(200..200));
}

/// Double-clicking a run of wide (2-cell) characters must include the full
/// width of the trailing character, otherwise the last glyph is left
/// half-selected. <https://github.com/wezterm/wezterm/issues/6733>
#[test]
fn double_click_range_wide() {
    // "日本語" occupies 6 columns (each character is 2 cells wide).
    let line: Line = "日本語".into();
    assert_eq!(line.len(), 6);
    // Clicking on any of its columns should select all 6 columns, so that the
    // final wide character's second column (index 5) is included.
    for click_col in 0..6 {
        let r = line.compute_double_click_range(click_col, |_| true);
        assert_eq!(r, DoubleClickRange::Range(0..6));
    }
}

#[test]
fn double_click_mixed_graphemes() {
    let line: Line = "a 日本👩‍💻 b".into();
    let mut compressed = line.clone();
    compressed.compress_for_scrollback();
    for line in [&line, &compressed] {
        for col in 2..8 {
            assert_eq!(
                line.compute_double_click_range(col, |s| s != " "),
                DoubleClickRange::Range(2..8)
            );
        }
        assert_eq!(
            line.compute_double_click_range(8, |s| s != " "),
            DoubleClickRange::Range(8..8)
        );
    }
}

#[test]
fn double_click_wrapped_wide_grapheme() {
    let mut line: Line = "a 日".into();
    let mut compressed = line.clone();
    compressed.compress_for_scrollback();
    for line in [&mut line, &mut compressed] {
        line.set_last_cell_was_wrapped(true, SEQ_ZERO);
        assert_eq!(
            line.compute_double_click_range(3, |s| s != " "),
            DoubleClickRange::RangeWithWrap(2..4)
        );
        line.set_last_cell_was_wrapped(false, SEQ_ZERO);
        assert!(!line.last_cell_was_wrapped());
    }
}

#[test]
fn grapheme_columns() {
    let line: Line = "e\u{301}日👩‍💻b".into();
    let mut compressed = line.clone();
    compressed.compress_for_scrollback();
    for line in [&line, &compressed] {
        for span in [0..1, 1..3, 3..5, 5..6] {
            for col in span.clone() {
                assert_eq!(line.cell_at_column(col).unwrap().columns(), span);
                assert_eq!(line.expand_to_cell_boundaries(col..col + 1), span);
                assert_eq!(line.expand_to_cell_boundaries(col..col), col..col);
            }
        }
        assert!(line.cell_at_column(6).is_none());
        assert_eq!(line.expand_to_cell_boundaries(2..4), 1..5);
        assert_eq!(line.expand_to_cell_boundaries(4..usize::MAX), 3..usize::MAX);
        assert_eq!(line.expand_to_cell_boundaries(7..10), 7..10);
    }
}

#[test]
fn copy_wide_graphemes_as_line() {
    let line: Line = "a日👩‍💻b".into();
    let copied = line.columns_as_line(1..6);
    assert_eq!(copied.len(), 5);
    assert_eq!(copied.as_str(), "日👩‍💻b");
}

#[test]
fn cluster_representation_basic() {
    let line: Line = "hello".into();
    let mut compressed = line.clone();
    compressed.compress_for_scrollback();
    k9::snapshot!(
        &compressed.cells,
        r#"
C(
    ClusteredLine {
        text: "hello",
        is_double_wide: None,
        clusters: Single(
            CellAttributes {
                attributes: 0,
                intensity: Normal,
                underline: None,
                blink: None,
                italic: false,
                reverse: false,
                strikethrough: false,
                invisible: false,
                wrapped: false,
                overline: false,
                semantic_type: Output,
                foreground: Default,
                background: Default,
                fat: None,
            },
        ),
        len: 5,
        last_cell_width: Some(
            1,
        ),
    },
)
"#
    );
    compressed.coerce_vec_storage();
    assert_eq!(line, compressed);
}

#[test]
fn cluster_representation_double_width() {
    let line: Line = "❤ 😍🤢he❤ 😍🤢llo❤ 😍🤢".into();
    let mut compressed = line.clone();
    compressed.compress_for_scrollback();
    k9::snapshot!(
        &compressed.cells,
        r#"
C(
    ClusteredLine {
        text: "❤ 😍🤢he❤ 😍🤢llo❤ 😍🤢",
        is_double_wide: Some(
            FixedBitSet {
                data: [
                    2626580,
                ],
                length: 23,
            },
        ),
        clusters: Single(
            CellAttributes {
                attributes: 0,
                intensity: Normal,
                underline: None,
                blink: None,
                italic: false,
                reverse: false,
                strikethrough: false,
                invisible: false,
                wrapped: false,
                overline: false,
                semantic_type: Output,
                foreground: Default,
                background: Default,
                fat: None,
            },
        ),
        len: 23,
        last_cell_width: Some(
            2,
        ),
    },
)
"#
    );
    compressed.coerce_vec_storage();
    assert_eq!(line, compressed);
}

#[test]
fn cluster_representation_empty() {
    let line = Line::from_cells(vec![], SEQ_ZERO);

    let mut compressed = line.clone();
    compressed.compress_for_scrollback();
    k9::snapshot!(
        &compressed.cells,
        r#"
C(
    ClusteredLine {
        text: "",
        is_double_wide: None,
        clusters: Empty,
        len: 0,
        last_cell_width: None,
    },
)
"#
    );
    compressed.coerce_vec_storage();
    assert_eq!(line, compressed);
}

#[test]
fn cluster_wrap_last() {
    let mut line: Line = "hello".into();
    line.compress_for_scrollback();
    line.set_last_cell_was_wrapped(true, 1);
    k9::snapshot!(
        line,
        r#"
Line {
    cells: C(
        ClusteredLine {
            text: "hello",
            is_double_wide: None,
            clusters: Many(
                [
                    Cluster {
                        cell_width: 4,
                        attrs: CellAttributes {
                            attributes: 0,
                            intensity: Normal,
                            underline: None,
                            blink: None,
                            italic: false,
                            reverse: false,
                            strikethrough: false,
                            invisible: false,
                            wrapped: false,
                            overline: false,
                            semantic_type: Output,
                            foreground: Default,
                            background: Default,
                            fat: None,
                        },
                    },
                    Cluster {
                        cell_width: 1,
                        attrs: CellAttributes {
                            attributes: 2048,
                            intensity: Normal,
                            underline: None,
                            blink: None,
                            italic: false,
                            reverse: false,
                            strikethrough: false,
                            invisible: false,
                            wrapped: true,
                            overline: false,
                            semantic_type: Output,
                            foreground: Default,
                            background: Default,
                            fat: None,
                        },
                    },
                ],
            ),
            len: 5,
            last_cell_width: Some(
                1,
            ),
        },
    ),
    zones: [],
    seqno: 1,
    bits: LineBits(
        0x0,
    ),
    appdata: Mutex {
        data: None,
        poisoned: false,
        ..
    },
}
"#
    );
}

fn bold() -> CellAttributes {
    use wezterm_cell::Intensity;
    let mut attr = CellAttributes::default();
    attr.set_intensity(Intensity::Bold);
    attr
}

#[test]
fn cluster_representation_attributes() {
    let line = Line::from_cells(
        vec![
            Cell::new_grapheme("a", CellAttributes::default(), None),
            Cell::new_grapheme("b", bold(), None),
            Cell::new_grapheme("c", CellAttributes::default(), None),
            Cell::new_grapheme("d", bold(), None),
        ],
        SEQ_ZERO,
    );

    let mut compressed = line.clone();
    compressed.compress_for_scrollback();
    k9::snapshot!(
        &compressed.cells,
        r#"
C(
    ClusteredLine {
        text: "abcd",
        is_double_wide: None,
        clusters: Many(
            [
                Cluster {
                    cell_width: 1,
                    attrs: CellAttributes {
                        attributes: 0,
                        intensity: Normal,
                        underline: None,
                        blink: None,
                        italic: false,
                        reverse: false,
                        strikethrough: false,
                        invisible: false,
                        wrapped: false,
                        overline: false,
                        semantic_type: Output,
                        foreground: Default,
                        background: Default,
                        fat: None,
                    },
                },
                Cluster {
                    cell_width: 1,
                    attrs: CellAttributes {
                        attributes: 1,
                        intensity: Bold,
                        underline: None,
                        blink: None,
                        italic: false,
                        reverse: false,
                        strikethrough: false,
                        invisible: false,
                        wrapped: false,
                        overline: false,
                        semantic_type: Output,
                        foreground: Default,
                        background: Default,
                        fat: None,
                    },
                },
                Cluster {
                    cell_width: 1,
                    attrs: CellAttributes {
                        attributes: 0,
                        intensity: Normal,
                        underline: None,
                        blink: None,
                        italic: false,
                        reverse: false,
                        strikethrough: false,
                        invisible: false,
                        wrapped: false,
                        overline: false,
                        semantic_type: Output,
                        foreground: Default,
                        background: Default,
                        fat: None,
                    },
                },
                Cluster {
                    cell_width: 1,
                    attrs: CellAttributes {
                        attributes: 1,
                        intensity: Bold,
                        underline: None,
                        blink: None,
                        italic: false,
                        reverse: false,
                        strikethrough: false,
                        invisible: false,
                        wrapped: false,
                        overline: false,
                        semantic_type: Output,
                        foreground: Default,
                        background: Default,
                        fat: None,
                    },
                },
            ],
        ),
        len: 4,
        last_cell_width: Some(
            1,
        ),
    },
)
"#
    );
    compressed.coerce_vec_storage();
    assert_eq!(line, compressed);
}

#[test]
fn cluster_append() {
    let mut cl = ClusteredLine::new();
    cl.append(Cell::new_grapheme("h", CellAttributes::default(), None));
    cl.append(Cell::new_grapheme("e", CellAttributes::default(), None));
    cl.append(Cell::new_grapheme("l", bold(), None));
    cl.append(Cell::new_grapheme("l", CellAttributes::default(), None));
    cl.append(Cell::new_grapheme("o", CellAttributes::default(), None));
    k9::snapshot!(
        cl,
        r#"
ClusteredLine {
    text: "hello",
    is_double_wide: None,
    clusters: Many(
        [
            Cluster {
                cell_width: 2,
                attrs: CellAttributes {
                    attributes: 0,
                    intensity: Normal,
                    underline: None,
                    blink: None,
                    italic: false,
                    reverse: false,
                    strikethrough: false,
                    invisible: false,
                    wrapped: false,
                    overline: false,
                    semantic_type: Output,
                    foreground: Default,
                    background: Default,
                    fat: None,
                },
            },
            Cluster {
                cell_width: 1,
                attrs: CellAttributes {
                    attributes: 1,
                    intensity: Bold,
                    underline: None,
                    blink: None,
                    italic: false,
                    reverse: false,
                    strikethrough: false,
                    invisible: false,
                    wrapped: false,
                    overline: false,
                    semantic_type: Output,
                    foreground: Default,
                    background: Default,
                    fat: None,
                },
            },
            Cluster {
                cell_width: 2,
                attrs: CellAttributes {
                    attributes: 0,
                    intensity: Normal,
                    underline: None,
                    blink: None,
                    italic: false,
                    reverse: false,
                    strikethrough: false,
                    invisible: false,
                    wrapped: false,
                    overline: false,
                    semantic_type: Output,
                    foreground: Default,
                    background: Default,
                    fat: None,
                },
            },
        ],
    ),
    len: 5,
    last_cell_width: Some(
        1,
    ),
}
"#
    );
}

#[test]
fn cluster_line_new() {
    let mut line = Line::new(1);
    line.set_cell(
        0,
        Cell::new_grapheme("h", CellAttributes::default(), None),
        1,
    );
    line.set_cell(
        1,
        Cell::new_grapheme("e", CellAttributes::default(), None),
        2,
    );
    line.set_cell(2, Cell::new_grapheme("l", bold(), None), 3);
    line.set_cell(
        3,
        Cell::new_grapheme("l", CellAttributes::default(), None),
        4,
    );
    line.set_cell(
        4,
        Cell::new_grapheme("o", CellAttributes::default(), None),
        5,
    );
    k9::snapshot!(
        line,
        r#"
Line {
    cells: C(
        ClusteredLine {
            text: "hello",
            is_double_wide: None,
            clusters: Many(
                [
                    Cluster {
                        cell_width: 2,
                        attrs: CellAttributes {
                            attributes: 0,
                            intensity: Normal,
                            underline: None,
                            blink: None,
                            italic: false,
                            reverse: false,
                            strikethrough: false,
                            invisible: false,
                            wrapped: false,
                            overline: false,
                            semantic_type: Output,
                            foreground: Default,
                            background: Default,
                            fat: None,
                        },
                    },
                    Cluster {
                        cell_width: 1,
                        attrs: CellAttributes {
                            attributes: 1,
                            intensity: Bold,
                            underline: None,
                            blink: None,
                            italic: false,
                            reverse: false,
                            strikethrough: false,
                            invisible: false,
                            wrapped: false,
                            overline: false,
                            semantic_type: Output,
                            foreground: Default,
                            background: Default,
                            fat: None,
                        },
                    },
                    Cluster {
                        cell_width: 2,
                        attrs: CellAttributes {
                            attributes: 0,
                            intensity: Normal,
                            underline: None,
                            blink: None,
                            italic: false,
                            reverse: false,
                            strikethrough: false,
                            invisible: false,
                            wrapped: false,
                            overline: false,
                            semantic_type: Output,
                            foreground: Default,
                            background: Default,
                            fat: None,
                        },
                    },
                ],
            ),
            len: 5,
            last_cell_width: Some(
                1,
            ),
        },
    ),
    zones: [],
    seqno: 5,
    bits: LineBits(
        0x0,
    ),
    appdata: Mutex {
        data: None,
        poisoned: false,
        ..
    },
}
"#
    );
}

#[test]
fn last_cluster_wrap_matches_visible_cell() {
    for text in ["", "plain", "A日", "e\u{301}👩‍💻"] {
        let mut line: Line = text.into();
        line.compress_for_scrollback();
        assert!(!line.last_cell_was_wrapped());
        for wrapped in [true, false, true] {
            line.set_last_cell_was_wrapped(wrapped, SEQ_ZERO);
            assert_eq!(line.last_cell_was_wrapped(), wrapped);
            assert_eq!(
                line.visible_cells().last().unwrap().attrs().wrapped(),
                wrapped
            );
        }
        // A wrapped run followed by unwrapped text is no longer the last run.
        line.set_cell(
            line.len(),
            Cell::new('x', CellAttributes::blank()),
            SEQ_ZERO,
        );
        assert!(!line.last_cell_was_wrapped());
    }
}

#[test]
fn compressed_wrap_matches_cell_storage() {
    for text in [
        "",
        "    ",
        "abcdef  ",
        "a  b c",
        "a\u{65e5}\u{672c}b",
        "e\u{301}\u{1f469}\u{200d}\u{1f4bb}xy",
        "a\u{65e5}  ",
    ] {
        let mut line = Line::from_text(text, &CellAttributes::blank(), SEQ_ZERO, None);
        for (i, cell) in line.cells_mut().iter_mut().enumerate() {
            cell.attrs_mut().set_italic(i % 3 == 1);
        }
        let mut compact = line.clone();
        compact.compress_for_scrollback();
        for width in 0..=9 {
            let expected = line.clone().wrap(width, 42);
            let got = compact.clone().wrap(width, 42);
            assert_eq!(expected.len(), got.len());
            for (a, b) in expected.iter().zip(&got) {
                assert_eq!(a.len(), b.len());
                assert_eq!(a.last_cell_was_wrapped(), b.last_cell_was_wrapped());
                assert_eq!(a.visible_cells().count(), b.visible_cells().count());
                for (x, y) in a.visible_cells().zip(b.visible_cells()) {
                    assert!(x.same_contents(&y));
                    assert_eq!(x.cell_index(), y.cell_index());
                }
            }
        }
    }
}

/// The compressed path builds each row directly, so it has to set the
/// hyperlink flag itself. Rows without a link must not inherit it.
#[test]
fn compressed_wrap_flags_only_rows_with_hyperlinks() {
    let mut linked = CellAttributes::blank();
    linked.set_hyperlink(Some(Arc::new(Hyperlink::new("https://example.com/"))));

    let mut line = Line::from_text("aaaa", &CellAttributes::blank(), SEQ_ZERO, None);
    line.append_line(Line::from_text("bbbb", &linked, SEQ_ZERO, None), SEQ_ZERO);
    line.append_line("cccc".into(), SEQ_ZERO);
    line.compress_for_scrollback();

    let flags: Vec<bool> = line
        .wrap(4, 1)
        .iter()
        .map(|row| row.has_hyperlink())
        .collect();
    assert_eq!(flags, vec![false, true, false]);
}

/// Compressing a line that ends in a wide cell must record the width of that
/// cell. Otherwise marking the line as wrapped splits the cell in half.
#[test]
fn compressed_line_ending_in_wide_cell_can_be_wrapped() {
    let mut line: Line = "ab日".into();
    line.compress_for_scrollback();
    line.set_last_cell_was_wrapped(true, SEQ_ZERO);

    let cells: Vec<(usize, usize, bool)> = line
        .visible_cells()
        .map(|c| (c.cell_index(), c.width(), c.attrs().wrapped()))
        .collect();
    assert_eq!(cells, vec![(0, 1, false), (1, 1, false), (2, 2, true)]);
}
