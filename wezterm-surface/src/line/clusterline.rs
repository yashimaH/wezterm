use crate::line::CellRef;
use core::convert::TryInto;
use core::num::NonZeroU8;
use finl_unicode::grapheme_clusters::Graphemes;
use fixedbitset::FixedBitSet;
#[cfg(feature = "use_serde")]
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use wezterm_cell::{Cell, CellAttributes};

extern crate alloc;
use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

#[cfg_attr(feature = "use_serde", derive(Serialize, Deserialize))]
#[derive(Debug, Clone, PartialEq)]
struct Cluster<A = CellAttributes> {
    cell_width: u16,
    attrs: A,
}

type ClusterRef<'a> = Cluster<&'a CellAttributes>;

impl Cluster {
    fn as_ref(&self) -> ClusterRef<'_> {
        Cluster {
            cell_width: self.cell_width,
            attrs: &self.attrs,
        }
    }
}

// A single run spans the whole line. Its width is already stored in
// ClusteredLine::len, so only the attributes need to fit alongside the
// discriminant in the space of a Vec.
#[derive(Debug, Clone, PartialEq)]
enum Clusters {
    Empty,
    Single(CellAttributes),
    Many(Vec<Cluster>),
}

impl Clusters {
    fn last(&self, len: u32) -> Option<ClusterRef<'_>> {
        match self {
            Self::Empty => None,
            Self::Single(attrs) => Some(Cluster {
                cell_width: len as u16,
                attrs,
            }),
            Self::Many(runs) => runs.last().map(Cluster::as_ref),
        }
    }

    fn split_first(&self, len: u32) -> (Option<ClusterRef<'_>>, core::slice::Iter<'_, Cluster>) {
        match self {
            Self::Many(runs) => {
                let mut iter = runs.iter();
                (iter.next().map(Cluster::as_ref), iter)
            }
            _ => (self.last(len), [].iter()),
        }
    }

    #[inline]
    fn append(&mut self, len: u32, width: u16, attrs: Cow<'_, CellAttributes>) {
        match self {
            Self::Empty => *self = Self::Single(attrs.into_owned()),
            Self::Single(first) => {
                if *first == *attrs && len <= (u16::MAX - width) as u32 {
                    return;
                }
                *self = Self::Many(vec![
                    Cluster {
                        cell_width: len as u16,
                        attrs: core::mem::take(first),
                    },
                    Cluster {
                        cell_width: width,
                        attrs: attrs.into_owned(),
                    },
                ]);
            }
            Self::Many(runs) => {
                let last = runs.last_mut().unwrap();
                if last.attrs == *attrs && last.cell_width <= u16::MAX - width {
                    last.cell_width += width;
                } else {
                    runs.push(Cluster {
                        cell_width: width,
                        attrs: attrs.into_owned(),
                    });
                }
            }
        }
    }

    // Trim cells from the last run, optionally replacing their attributes.
    // Keep the vector until after the replacement so changing a wrap flag
    // on a two-run line can reuse its allocation.
    fn replace_tail(&mut self, len: u32, width: u16, replacement: Option<CellAttributes>) {
        let remaining = len - width as u32;
        if remaining == 0 {
            *self = Self::Empty;
        } else if let Self::Many(runs) = self {
            let last = runs.last_mut().unwrap();
            last.cell_width -= width;
            if last.cell_width == 0 {
                runs.pop();
            }
        }
        if let Some(attrs) = replacement {
            self.append(remaining, width, Cow::Owned(attrs));
        }
        if let Self::Many(runs) = self {
            if runs.len() == 1 {
                *self = Self::Single(runs.pop().unwrap().attrs);
            }
        }
    }
}

/// Stores line data as a contiguous string and a series of
/// clusters of attribute data describing attributed ranges
/// within the line
#[cfg_attr(feature = "use_serde", derive(Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ClusteredLine {
    pub text: String,
    #[cfg_attr(feature = "use_serde", serde(deserialize_with = "deserialize_bitset"))]
    is_double_wide: Option<Box<FixedBitSet>>,
    #[cfg_attr(
        feature = "use_serde",
        serde(deserialize_with = "deserialize_clusters")
    )]
    clusters: Clusters,
    /// Length, measured in cells
    len: u32,
    last_cell_width: Option<NonZeroU8>,
}

#[cfg(feature = "use_serde")]
fn deserialize_clusters<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Clusters, D::Error> {
    let mut runs = Vec::<Cluster>::deserialize(deserializer)?;
    Ok(match runs.len() {
        0 => Clusters::Empty,
        1 => Clusters::Single(runs.pop().unwrap().attrs),
        _ => Clusters::Many(runs),
    })
}

#[cfg(feature = "use_serde")]
fn deserialize_bitset<'de, D>(deserializer: D) -> Result<Option<Box<FixedBitSet>>, D::Error>
where
    D: Deserializer<'de>,
{
    let wide_indices = <Vec<usize>>::deserialize(deserializer)?;
    if wide_indices.is_empty() {
        Ok(None)
    } else {
        let max_idx = wide_indices.iter().max().unwrap_or(&1);
        let mut bitset = FixedBitSet::with_capacity(max_idx + 1);
        for idx in wide_indices {
            bitset.set(idx, true);
        }
        Ok(Some(Box::new(bitset)))
    }
}

// Preserve the wire format: a list of wide cell indices and a sequence
// of (width, attributes) runs, even for a single inline run.
#[cfg(feature = "use_serde")]
impl Serialize for ClusteredLine {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut line = serializer.serialize_struct("ClusteredLine", 5)?;
        line.serialize_field("text", &self.text)?;
        let wide_indices: Vec<_> = self
            .is_double_wide
            .iter()
            .flat_map(|bits| bits.ones())
            .collect();
        line.serialize_field("is_double_wide", &wide_indices)?;
        match &self.clusters {
            Clusters::Many(runs) => line.serialize_field("clusters", runs)?,
            _ => line.serialize_field("clusters", self.clusters.last(self.len).as_slice())?,
        }
        line.serialize_field("len", &self.len)?;
        line.serialize_field("last_cell_width", &self.last_cell_width)?;
        line.end()
    }
}

impl ClusteredLine {
    pub fn new() -> Self {
        Self {
            text: String::with_capacity(80),
            is_double_wide: None,
            clusters: Clusters::Empty,
            len: 0,
            last_cell_width: None,
        }
    }

    pub fn to_cell_vec(&self) -> Vec<Cell> {
        let mut cells = Vec::with_capacity(self.len());

        for c in self.iter() {
            c.append_to(&mut cells);
        }

        cells
    }

    pub fn from_cell_vec<'a>(hint: usize, iter: impl Iterator<Item = CellRef<'a>>) -> Self {
        let mut is_double_wide = None;
        let mut text = String::with_capacity(hint);
        let mut clusters = Clusters::Empty;
        let mut len = 0;
        let mut last_cell_width = None;

        for cell in iter {
            let width = cell.width();
            clusters.append(len as u32, width as u16, Cow::Borrowed(cell.attrs()));
            len += width;
            last_cell_width = NonZeroU8::new(width as u8);

            if width > 1 {
                is_double_wide
                    .get_or_insert_with(|| Box::new(FixedBitSet::with_capacity(hint)))
                    .set(cell.cell_index(), true);
            }

            text.push_str(cell.str());
        }

        Self {
            text,
            is_double_wide,
            clusters,
            len: len.try_into().unwrap(),
            last_cell_width,
        }
    }

    pub fn len(&self) -> usize {
        self.len as usize
    }

    /// Split the text and its attribute runs without rebuilding every cell.
    /// Report false for representations that require the general cell path.
    pub fn wrap_rows(&self, width: usize, mut emit: impl FnMut(Self, bool)) -> bool {
        let ascii = self.text.is_ascii();
        if width == 0
            || self.text.is_empty()
            || self.text.contains('\r')
            || (ascii && (self.is_double_wide.is_some() || self.text.len() != self.len()))
            || (!ascii && self.text.ends_with(' '))
        {
            return false;
        }
        // The general path trims trailing space cells but keeps all-blank lines.
        let text = self.text.trim_end_matches(' ');
        if text.is_empty() {
            return false;
        }

        let mut graphemes = Graphemes::new(text).peekable();
        let (mut run, mut runs) = self.clusters.split_first(self.len);
        let mut used = 0;
        let mut offset = 0;
        let mut column = 0;
        while offset < text.len() {
            let start = offset;
            let mut wide = None;
            let mut len = 0;
            let mut last_width = 1;
            if ascii {
                len = width.min(text.len() - start);
                offset += len;
            } else {
                // Grapheme boundaries and terminal column widths are distinct.
                // Keep a wide grapheme intact even in a one-column terminal.
                while let Some(g) = graphemes.peek() {
                    let w = if self.is_double_wide(column + len) {
                        2
                    } else {
                        1
                    };
                    if len != 0 && len + w > width {
                        break;
                    }
                    if w == 2 {
                        wide.get_or_insert_with(|| {
                            Box::new(FixedBitSet::with_capacity(width.min(self.len())))
                        })
                        .set(len, true);
                    }
                    last_width = w;
                    len += w;
                    offset += g.len();
                    graphemes.next();
                }
                if len == 0 {
                    return false;
                }
            }
            let mut clusters = Clusters::Empty;
            let mut remaining = len;
            let mut hyperlink = false;
            while remaining != 0 {
                let Some(current) = &run else { return false };
                let total = current.cell_width as usize;
                if used >= total {
                    return false;
                }
                let take = remaining.min(total - used);
                hyperlink |= current.attrs.hyperlink().is_some();
                clusters.append(
                    (len - remaining) as u32,
                    take as u16,
                    Cow::Borrowed(current.attrs),
                );

                used += take;
                remaining -= take;
                if used == total {
                    run = runs.next().map(Cluster::as_ref);
                    used = 0;
                }
            }
            column += len;
            let mut row = Self {
                text: String::from(&text[start..offset]),
                clusters,
                is_double_wide: wide,
                len: len as u32,
                last_cell_width: NonZeroU8::new(last_width as u8),
            };
            if offset < text.len() {
                row.set_last_cell_was_wrapped(true);
            }
            emit(row, hyperlink);
        }
        column == self.len() - (self.text.len() - text.len())
    }

    pub fn last_cell_was_wrapped(&self) -> bool {
        self.clusters
            .last(self.len)
            .is_some_and(|c| c.attrs.wrapped())
    }

    fn is_double_wide(&self, cell_index: usize) -> bool {
        match &self.is_double_wide {
            Some(bitset) => bitset.contains(cell_index),
            None => false,
        }
    }

    pub fn iter(&self) -> ClusterLineCellIter<'_> {
        let (cluster, clusters) = self.clusters.split_first(self.len);
        ClusterLineCellIter {
            graphemes: Graphemes::new(&self.text),
            clusters,
            cluster,
            idx: 0,
            cluster_total: 0,
            line: self,
        }
    }

    pub fn append_grapheme(&mut self, text: &str, cell_width: usize, attrs: CellAttributes) {
        self.append_impl(text, cell_width as u16, Cow::Owned(attrs));
    }

    pub fn append(&mut self, cell: Cell) {
        self.append_impl(cell.str(), cell.width() as u16, Cow::Borrowed(cell.attrs()));
    }

    #[inline]
    fn append_impl(&mut self, text: &str, cell_width: u16, attrs: Cow<'_, CellAttributes>) {
        let new_cell_index = self.len as usize;
        self.clusters.append(self.len, cell_width, attrs);
        self.text.push_str(text);

        if cell_width > 1 {
            let bitset = self
                .is_double_wide
                .get_or_insert_with(|| Box::new(FixedBitSet::with_capacity(new_cell_index + 1)));
            bitset.grow(new_cell_index + 1);
            bitset.set(new_cell_index, true);
        }
        self.last_cell_width = NonZeroU8::new(cell_width as u8);
        self.len += cell_width as u32;
    }

    pub fn prune_trailing_blanks(&mut self) -> bool {
        let mut spaces = self.text.len() - self.text.trim_end_matches(' ').len();
        let old_len = self.len;
        while spaces > 0 {
            let Some(last) = self.clusters.last(self.len) else {
                break;
            };
            if *last.attrs != CellAttributes::blank() || last.cell_width == 0 {
                break;
            }
            let count = spaces.min(last.cell_width as usize);
            self.clusters.replace_tail(self.len, count as u16, None);
            self.text.truncate(self.text.len() - count);
            self.len -= count as u32;
            self.last_cell_width = None;
            spaces -= count;
        }
        self.len != old_len
    }

    fn compute_last_cell_width(&mut self) -> Option<NonZeroU8> {
        if self.last_cell_width.is_none() {
            if let Some(last_cell) = self.iter().last() {
                self.last_cell_width = NonZeroU8::new(last_cell.width() as u8);
            }
        }
        self.last_cell_width
    }

    pub fn set_last_cell_was_wrapped(&mut self, wrapped: bool) {
        let Some(width) = self.compute_last_cell_width() else {
            return;
        };
        let Some(last) = self.clusters.last(self.len) else {
            return;
        };
        if last.attrs.wrapped() == wrapped {
            return;
        }
        let width = width.get() as u16;
        let mut attrs = last.attrs.clone();
        attrs.set_wrapped(wrapped);
        self.clusters.replace_tail(self.len, width, Some(attrs));
    }
}

pub(crate) struct ClusterLineCellIter<'a> {
    graphemes: Graphemes<'a>,
    clusters: core::slice::Iter<'a, Cluster>,
    cluster: Option<ClusterRef<'a>>,
    idx: usize,
    cluster_total: usize,
    line: &'a ClusteredLine,
}

impl<'a> Iterator for ClusterLineCellIter<'a> {
    type Item = CellRef<'a>;

    fn next(&mut self) -> Option<CellRef<'a>> {
        let text = self.graphemes.next()?;

        let cell_index = self.idx;
        let width = if self.line.is_double_wide(cell_index) {
            2
        } else {
            1
        };
        self.idx += width;
        self.cluster_total += width;
        let cluster = self.cluster.as_ref()?;
        let attrs = cluster.attrs;
        if self.cluster_total >= cluster.cell_width as usize {
            self.cluster = self.clusters.next().map(Cluster::as_ref);
            self.cluster_total = 0;
        }

        Some(CellRef::ClusterRef {
            cell_index,
            width,
            text,
            attrs,
        })
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn widening_a_wrapped_line_does_not_preserve_old_breaks() {
        let text = "x".repeat(180);
        let mut line = ClusteredLine::new();
        for _ in 0..text.len() {
            line.append_grapheme("x", 1, CellAttributes::blank());
        }

        for width in 80..=120 {
            let mut rows = vec![];
            assert!(line.wrap_rows(width, |row, _| rows.push(row)));
            // Only the last cell of a wrapped row has different attributes.
            assert!(
                matches!(&rows[0].clusters, Clusters::Many(runs) if runs.len() == 2),
                "width = {}",
                width
            );
            assert!(rows[0].last_cell_was_wrapped());

            // Mirror Screen::rewrap_lines: keep the first row and append
            // the other rows after removing the old wrap markers.
            let mut rows = rows.into_iter();
            line = rows.next().unwrap();
            line.set_last_cell_was_wrapped(false);
            for mut row in rows {
                if row.last_cell_was_wrapped() {
                    row.set_last_cell_was_wrapped(false);
                }
                for cell in row.iter() {
                    line.append_grapheme(cell.str(), cell.width(), cell.attrs().clone());
                }
            }
            assert_eq!(line.text, text);
        }
    }

    #[test]
    fn wrapping_keeps_runs_that_cannot_be_merged() {
        let mut line = ClusteredLine::new();
        for _ in 0..=u16::MAX {
            line.append_grapheme("x", 1, CellAttributes::blank());
        }
        assert_eq!(ClusteredLine::from_cell_vec(line.len(), line.iter()), line);
        line.set_last_cell_was_wrapped(true);
        line.set_last_cell_was_wrapped(false);
        assert!(line.wrap_rows(line.len(), |row, _| {
            let Clusters::Many(runs) = row.clusters else {
                panic!("expected two runs")
            };
            assert_eq!(runs.len(), 2);
            assert_eq!(runs[0].cell_width, u16::MAX);
            assert_eq!(runs[1].cell_width, 1);
        }));
    }

    #[test]
    fn single_run_storage() {
        let mut line = ClusteredLine::new();
        assert_eq!(line.clusters, Clusters::Empty);
        for ch in "plain text".chars() {
            line.append(Cell::new(ch, CellAttributes::blank()));
        }
        assert_eq!(line.clusters, Clusters::Single(CellAttributes::blank()));
        assert!(line.is_double_wide.is_none());
        line.append_grapheme("日", 2, CellAttributes::blank());
        assert_eq!(line.clusters, Clusters::Single(CellAttributes::blank()));
        assert!(line.is_double_wide(10));

        let original = line.clone();
        line.set_last_cell_was_wrapped(true);
        assert!(matches!(&line.clusters, Clusters::Many(runs)
            if runs.len() == 2 && runs[0].cell_width == 10 && runs[1].cell_width == 2));
        line.set_last_cell_was_wrapped(false);
        assert_eq!(line, original);
    }

    #[test]
    fn pruning_restores_inline_or_empty_storage() {
        let mut line = ClusteredLine::new();
        line.append(Cell::blank());
        assert!(line.prune_trailing_blanks());
        assert_eq!(line, ClusteredLine::new());

        let mut italic = CellAttributes::blank();
        italic.set_italic(true);
        line.append_grapheme("日", 2, italic.clone());
        line.append_grapheme(" ", 1, italic.clone());
        line.append(Cell::blank());
        line.append(Cell::blank());
        assert!(line.prune_trailing_blanks());
        assert_eq!(line.clusters, Clusters::Single(italic));
        assert_eq!(line.text, "日 ");
        assert_eq!(line.len(), 3);
        assert!(!line.prune_trailing_blanks());
        line.append(Cell::new('x', CellAttributes::blank()));
        assert_eq!(line.iter().last().unwrap().cell_index(), 3);
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn memory_usage() {
        assert_eq!(core::mem::size_of::<Cluster>(), 24);
        assert_eq!(core::mem::size_of::<Clusters>(), 24);
        #[cfg(all(feature = "appdata", target_os = "windows"))]
        assert_eq!(core::mem::size_of::<crate::Line>(), 128);

        assert_eq!(core::mem::size_of::<ClusteredLine>(), 64);
        assert_eq!(core::mem::size_of::<String>(), 24);
        assert_eq!(core::mem::size_of::<Vec<Cluster>>(), 24);
        assert_eq!(core::mem::size_of::<Option<Box<FixedBitSet>>>(), 8);
        assert_eq!(core::mem::size_of::<Option<NonZeroU8>>(), 1);
    }
}
