use crate::line::CellRef;
use core::convert::TryInto;
use core::num::NonZeroU8;
use finl_unicode::grapheme_clusters::Graphemes;
use fixedbitset::FixedBitSet;
#[cfg(feature = "use_serde")]
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use wezterm_cell::{Cell, CellAttributes};

extern crate alloc;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

#[cfg_attr(feature = "use_serde", derive(Serialize, Deserialize))]
#[derive(Debug, Clone, PartialEq)]
struct Cluster {
    cell_width: u16,
    attrs: CellAttributes,
}

/// Stores line data as a contiguous string and a series of
/// clusters of attribute data describing attributed ranges
/// within the line
#[cfg_attr(feature = "use_serde", derive(Serialize, Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ClusteredLine {
    pub text: String,
    #[cfg_attr(
        feature = "use_serde",
        serde(
            deserialize_with = "deserialize_bitset",
            serialize_with = "serialize_bitset"
        )
    )]
    is_double_wide: Option<Box<FixedBitSet>>,
    clusters: Vec<Cluster>,
    /// Length, measured in cells
    len: u32,
    last_cell_width: Option<NonZeroU8>,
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

/// Serialize the bitset as a vector of the indices of just the 1 bits;
/// the thesis is that most of the cells on a given line are single width.
/// That may not be strictly true for users that heavily use asian scripts,
/// but we'll start with this and see if we need to improve it.
#[cfg(feature = "use_serde")]
fn serialize_bitset<S>(value: &Option<Box<FixedBitSet>>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let mut wide_indices: Vec<usize> = vec![];
    if let Some(bits) = value {
        for idx in bits.ones() {
            wide_indices.push(idx);
        }
    }
    wide_indices.serialize(serializer)
}

impl ClusteredLine {
    pub fn new() -> Self {
        Self {
            text: String::with_capacity(80),
            is_double_wide: None,
            clusters: vec![],
            len: 0,
            last_cell_width: None,
        }
    }

    pub fn to_cell_vec(&self) -> Vec<Cell> {
        let mut cells = Vec::with_capacity(self.len());

        for c in self.iter() {
            cells.push(c.as_cell());
            for _ in 1..c.width() {
                cells.push(Cell::blank_with_attrs(c.attrs().clone()));
            }
        }

        cells
    }

    pub fn from_cell_vec<'a>(hint: usize, iter: impl Iterator<Item = CellRef<'a>>) -> Self {
        let mut last_cluster: Option<Cluster> = None;
        let mut is_double_wide = None;
        let mut text = String::with_capacity(hint);
        let mut clusters = Vec::with_capacity(hint.min(1));
        let mut len = 0;
        let mut last_cell_width = None;

        for cell in iter {
            len += cell.width();
            last_cell_width = NonZeroU8::new(cell.width() as u8);

            if cell.width() > 1 {
                is_double_wide
                    .get_or_insert_with(|| Box::new(FixedBitSet::with_capacity(hint)))
                    .set(cell.cell_index(), true);
            }

            text.push_str(cell.str());

            last_cluster = match last_cluster.take() {
                None => Some(Cluster {
                    cell_width: cell.width() as u16,
                    attrs: cell.attrs().clone(),
                }),
                Some(cluster) if cluster.attrs != *cell.attrs() => {
                    clusters.push(cluster);
                    Some(Cluster {
                        cell_width: cell.width() as u16,
                        attrs: cell.attrs().clone(),
                    })
                }
                Some(mut cluster) => {
                    cluster.cell_width += cell.width() as u16;
                    Some(cluster)
                }
            };
        }

        if let Some(cluster) = last_cluster.take() {
            clusters.push(cluster);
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
        let mut runs = self.clusters.iter();
        let mut run = runs.next();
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
            let mut clusters: Vec<Cluster> = Vec::with_capacity(1);
            let mut remaining = len;
            let mut hyperlink = false;
            while remaining != 0 {
                let Some(current) = run else { return false };
                let total = current.cell_width as usize;
                if used >= total {
                    return false;
                }
                let take = remaining.min(total - used);
                hyperlink |= current.attrs.hyperlink().is_some();
                // Clearing a wrap marker leaves a separate run at the old
                // break. Coalesce it when copying, respecting the u16 limit.
                let width = take as u16;
                match clusters.last_mut() {
                    Some(last)
                        if last.attrs == current.attrs && last.cell_width <= u16::MAX - width =>
                    {
                        last.cell_width += width;
                    }
                    _ => clusters.push(Cluster {
                        cell_width: width,
                        attrs: current.attrs.clone(),
                    }),
                }
                used += take;
                remaining -= take;
                if used == total {
                    run = runs.next();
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
        self.clusters.last().is_some_and(|c| c.attrs.wrapped())
    }

    fn push_cluster(&mut self, cluster: Cluster) {
        // Most log lines have one attribute run. Reserve only its slot
        // and leave the cluster vector unallocated until the first append.
        if self.clusters.is_empty() {
            self.clusters.reserve_exact(1);
        }
        self.clusters.push(cluster);
    }

    fn is_double_wide(&self, cell_index: usize) -> bool {
        match &self.is_double_wide {
            Some(bitset) => bitset.contains(cell_index),
            None => false,
        }
    }

    pub fn iter(&self) -> ClusterLineCellIter<'_> {
        let mut clusters = self.clusters.iter();
        let cluster = clusters.next();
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
        let cell_width = cell_width as u16;
        let new_cluster = match self.clusters.last() {
            Some(cluster) => {
                if cluster.attrs != attrs {
                    true
                } else {
                    // If we overflow the max length of a run,
                    // then we need a new cluster
                    let (_, did_overflow) = cluster.cell_width.overflowing_add(cell_width);
                    did_overflow
                }
            }
            None => true,
        };
        let new_cell_index = self.len as usize;
        if new_cluster {
            self.push_cluster(Cluster { attrs, cell_width });
        } else if let Some(cluster) = self.clusters.last_mut() {
            cluster.cell_width += cell_width;
        }
        self.text.push_str(text);

        if cell_width > 1 {
            let bitset = match self.is_double_wide.take() {
                Some(mut bitset) => {
                    bitset.grow(new_cell_index + 1);
                    bitset.set(new_cell_index, true);
                    bitset
                }
                None => {
                    let mut bitset = FixedBitSet::with_capacity(new_cell_index + 1);
                    bitset.set(new_cell_index, true);
                    Box::new(bitset)
                }
            };
            self.is_double_wide.replace(bitset);
        }
        self.last_cell_width = NonZeroU8::new(cell_width as u8);
        self.len += cell_width as u32;
    }

    pub fn append(&mut self, cell: Cell) {
        let cell_width = cell.width() as u16;
        let new_cluster = match self.clusters.last() {
            Some(cluster) => {
                if cluster.attrs != *cell.attrs() {
                    true
                } else {
                    // If we overflow the max length of a run,
                    // then we need a new cluster
                    let (_, did_overflow) = cluster.cell_width.overflowing_add(cell_width);
                    did_overflow
                }
            }
            None => true,
        };
        let new_cell_index = self.len as usize;
        if new_cluster {
            self.push_cluster(Cluster {
                attrs: (*cell.attrs()).clone(),
                cell_width,
            });
        } else if let Some(cluster) = self.clusters.last_mut() {
            cluster.cell_width += cell_width;
        }
        self.text.push_str(cell.str());

        if cell_width > 1 {
            let bitset = match self.is_double_wide.take() {
                Some(mut bitset) => {
                    bitset.grow(new_cell_index + 1);
                    bitset.set(new_cell_index, true);
                    bitset
                }
                None => {
                    let mut bitset = FixedBitSet::with_capacity(new_cell_index + 1);
                    bitset.set(new_cell_index, true);
                    Box::new(bitset)
                }
            };
            self.is_double_wide.replace(bitset);
        }
        self.last_cell_width = NonZeroU8::new(cell_width as u8);
        self.len += cell_width as u32;
    }

    pub fn prune_trailing_blanks(&mut self) -> bool {
        let num_spaces = self.text.chars().rev().take_while(|&c| c == ' ').count();
        if num_spaces == 0 {
            return false;
        }

        let blank = CellAttributes::blank();
        let mut pruned = false;
        for _ in 0..num_spaces {
            let mut need_pop = false;
            if let Some(cluster) = self.clusters.last_mut() {
                if cluster.attrs != blank {
                    break;
                }
                cluster.cell_width -= 1;
                self.text.pop();
                self.len -= 1;
                self.last_cell_width.take();
                pruned = true;
                if cluster.cell_width == 0 {
                    need_pop = true;
                }
            }
            if need_pop {
                self.clusters.pop();
            }
        }

        pruned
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
        if let Some(width) = self.compute_last_cell_width() {
            let width = width.get() as u16;
            if let Some(last_cluster) = self.clusters.last_mut() {
                let mut attrs = last_cluster.attrs.clone();
                attrs.set_wrapped(wrapped);

                if last_cluster.cell_width == width {
                    // Re-purpose final cluster
                    last_cluster.attrs = attrs;
                } else {
                    last_cluster.cell_width -= width;
                    self.clusters.push(Cluster {
                        cell_width: width,
                        attrs,
                    });
                }
            }
        }
    }
}

pub(crate) struct ClusterLineCellIter<'a> {
    graphemes: Graphemes<'a>,
    clusters: core::slice::Iter<'a, Cluster>,
    cluster: Option<&'a Cluster>,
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
        let attrs = &self.cluster.as_ref()?.attrs;

        if self.cluster_total >= self.cluster.as_ref()?.cell_width as usize {
            self.cluster = self.clusters.next();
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
            assert_eq!(rows[0].clusters.len(), 2, "width = {}", width);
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
        assert!(line.wrap_rows(line.len(), |row, _| {
            assert_eq!(row.clusters.len(), 2);
            assert_eq!(row.clusters[0].cell_width, u16::MAX);
            assert_eq!(row.clusters[1].cell_width, 1);
        }));
    }

    #[test]
    fn single_run_storage() {
        let mut line = ClusteredLine::new();
        assert_eq!(line.clusters.capacity(), 0);
        for ch in "plain text".chars() {
            line.append(Cell::new(ch, CellAttributes::blank()));
        }
        assert_eq!(line.clusters.capacity(), 1);
        assert!(line.is_double_wide.is_none());
        line.append_grapheme("日", 2, CellAttributes::blank());
        assert_eq!(line.clusters.len(), 1);
        assert!(line.is_double_wide(10));
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn memory_usage() {
        assert_eq!(core::mem::size_of::<ClusteredLine>(), 64);
        assert_eq!(core::mem::size_of::<String>(), 24);
        assert_eq!(core::mem::size_of::<Vec<Cluster>>(), 24);
        assert_eq!(core::mem::size_of::<Option<Box<FixedBitSet>>>(), 8);
        assert_eq!(core::mem::size_of::<Option<NonZeroU8>>(), 1);
    }
}
