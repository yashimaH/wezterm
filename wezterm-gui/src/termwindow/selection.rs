use crate::selection::{Selection, SelectionCoordinate, SelectionMode, SelectionRange};
use ::window::WindowOps;
use mux::pane::{Pane, PaneId};
use std::cell::RefMut;
use std::ops::Range;
use std::sync::Arc;
use termwiz::surface::Line;
use wezterm_term::{ClickPosition, StableRowIndex};

pub(super) struct MousePosition {
    pub click: ClickPosition,
    pub stable_row: StableRowIndex,
    /// Columns occupied by the grapheme under the pointer.
    pub columns: Range<usize>,
}

impl MousePosition {
    fn selection_column(&self, mode: SelectionMode, column_width: isize) -> usize {
        match mode {
            SelectionMode::Cell | SelectionMode::Block => {
                // A drag selects through a grapheme once it crosses its midpoint.
                let offset = (self.click.column - self.columns.start) as isize * column_width
                    + self.click.x_pixel_offset;
                if offset * 2 < self.columns.len() as isize * column_width {
                    self.columns.start
                } else {
                    self.columns.end
                }
            }
            // Double clicks and semantic selections target the grapheme itself.
            _ => self.columns.start,
        }
    }
}

impl super::TermWindow {
    pub fn selection(&self, pane_id: PaneId) -> RefMut<'_, Selection> {
        RefMut::map(self.pane_state(pane_id), |state| &mut state.selection)
    }

    /// Returns the selection region as a series of Line
    pub fn selection_lines(&self, pane: &Arc<dyn Pane>) -> Vec<Line> {
        let mut result = vec![];

        let rectangular = self.selection(pane.pane_id()).rectangular;
        if let Some(sel) = self
            .selection(pane.pane_id())
            .range
            .as_ref()
            .map(|r| r.normalize())
        {
            let mut last_was_wrapped = false;
            let first_row = sel.rows().start;
            let last_row = sel.rows().end;

            for line in pane.get_logical_lines(sel.rows()) {
                if result.is_empty() || !last_was_wrapped {
                    result.push(Line::with_width(0, line.physical_lines[0].current_seqno()));
                }
                let last_idx = line.physical_lines.len().saturating_sub(1);
                for (idx, phys) in line.physical_lines.iter().enumerate() {
                    let this_row = line.first_row + idx as StableRowIndex;
                    if this_row >= first_row && this_row < last_row {
                        let cols = sel.cols_for_row(this_row, rectangular, phys);
                        last_was_wrapped = cols.end >= phys.len() && phys.last_cell_was_wrapped();
                        let mut col_span = phys.columns_as_line(cols);
                        let seqno = col_span.current_seqno();
                        // Only trim trailing whitespace if we are the last line
                        // in a wrapped sequence
                        if idx == last_idx {
                            col_span.prune_trailing_blanks(seqno);
                        }

                        result
                            .last_mut()
                            .map(|line| line.append_line(col_span, seqno));
                    }
                }
            }
        }

        result
    }

    /// Returns the selection text only
    pub fn selection_text(&self, pane: &Arc<dyn Pane>) -> String {
        let mut s = String::new();
        let rectangular = self.selection(pane.pane_id()).rectangular;
        if let Some(sel) = self
            .selection(pane.pane_id())
            .range
            .as_ref()
            .map(|r| r.normalize())
        {
            let mut last_was_wrapped = false;
            let first_row = sel.rows().start;
            let last_row = sel.rows().end;

            for line in pane.get_logical_lines(sel.rows()) {
                if !s.is_empty() && !last_was_wrapped {
                    s.push('\n');
                }
                let last_idx = line.physical_lines.len().saturating_sub(1);
                for (idx, phys) in line.physical_lines.iter().enumerate() {
                    let this_row = line.first_row + idx as StableRowIndex;
                    if this_row >= first_row && this_row < last_row {
                        let cols = sel.cols_for_row(this_row, rectangular, phys);
                        last_was_wrapped = cols.end >= phys.len() && phys.last_cell_was_wrapped();
                        let col_span = phys.columns_as_str(cols);
                        // Only trim trailing whitespace if we are the last line
                        // in a wrapped sequence
                        if idx == last_idx {
                            s.push_str(col_span.trim_end());
                        } else {
                            s.push_str(&col_span);
                        }
                    }
                }
            }
        }

        s
    }

    pub fn clear_selection(&mut self, pane: &Arc<dyn Pane>) {
        let mut selection = self.selection(pane.pane_id());
        selection.clear();
        selection.seqno = pane.get_current_seqno();
        self.window.as_ref().unwrap().invalidate();
    }

    fn mouse_selection_coordinate(
        &self,
        pane_id: PaneId,
        mode: SelectionMode,
    ) -> Option<(SelectionCoordinate, ClickPosition)> {
        let state = self.pane_state(pane_id);
        let position = state.mouse_terminal_coords.as_ref()?;
        let column = position.selection_column(mode, self.render_metrics.cell_size.width);
        Some((
            SelectionCoordinate::x_y(column, position.stable_row),
            position.click,
        ))
    }

    pub fn extend_selection_at_mouse_cursor(&mut self, mode: SelectionMode, pane: &Arc<dyn Pane>) {
        self.selection(pane.pane_id()).seqno = pane.get_current_seqno();
        let Some((cursor, click)) = self.mouse_selection_coordinate(pane.pane_id(), mode) else {
            return;
        };
        match mode {
            SelectionMode::Cell | SelectionMode::Block => {
                let mut selection = self.selection(pane.pane_id());
                let origin = *selection.origin.get_or_insert(cursor);
                selection.rectangular = mode == SelectionMode::Block;
                selection.range =
                    SelectionRange::between_boundaries(origin, cursor, selection.rectangular);
            }
            SelectionMode::Word => {
                let end_word = SelectionRange::word_around(cursor, &**pane);

                let start_coord = self
                    .selection(pane.pane_id())
                    .origin
                    .clone()
                    .unwrap_or(end_word.start);
                let start_word = SelectionRange::word_around(start_coord, &**pane);

                let selection_range = start_word.extend_with(end_word);
                self.selection(pane.pane_id()).range = Some(selection_range);
                self.selection(pane.pane_id()).rectangular = false;
            }
            SelectionMode::Line => {
                let end_line = SelectionRange::line_around(cursor, &**pane);

                let start_coord = self
                    .selection(pane.pane_id())
                    .origin
                    .clone()
                    .unwrap_or(end_line.start);
                let start_line = SelectionRange::line_around(start_coord, &**pane);

                let selection_range = start_line.extend_with(end_line);
                self.selection(pane.pane_id()).range = Some(selection_range);
                self.selection(pane.pane_id()).rectangular = false;
            }
            SelectionMode::SemanticZone => {
                let end_word = SelectionRange::zone_around(cursor, &**pane);

                let start_coord = self
                    .selection(pane.pane_id())
                    .origin
                    .clone()
                    .unwrap_or(end_word.start);
                let start_word = SelectionRange::zone_around(start_coord, &**pane);

                let selection_range = start_word.extend_with(end_word);
                self.selection(pane.pane_id()).range = Some(selection_range);
                self.selection(pane.pane_id()).rectangular = false;
            }
        }

        let dims = pane.get_dimensions();

        // Scroll viewport when mouse mouves out of its vertical bounds
        if click.row == 0 && click.y_pixel_offset < 0 {
            self.set_viewport(pane.pane_id(), Some(cursor.y.saturating_sub(1)), dims);
        } else if click.row >= dims.viewport_rows as i64 {
            let top = self
                .get_viewport(pane.pane_id())
                .unwrap_or(dims.physical_top);
            self.set_viewport(pane.pane_id(), Some(top + 1), dims);
        }

        self.window.as_ref().unwrap().invalidate();
    }

    pub fn select_text_at_mouse_cursor(&mut self, mode: SelectionMode, pane: &Arc<dyn Pane>) {
        let Some((cursor, _)) = self.mouse_selection_coordinate(pane.pane_id(), mode) else {
            return;
        };
        match mode {
            SelectionMode::Line => {
                let selection_range = SelectionRange::line_around(cursor, &**pane);

                self.selection(pane.pane_id()).origin = Some(cursor);
                self.selection(pane.pane_id()).range = Some(selection_range);
                self.selection(pane.pane_id()).rectangular = false;
            }
            SelectionMode::Word => {
                let selection_range = SelectionRange::word_around(cursor, &**pane);

                self.selection(pane.pane_id()).origin = Some(selection_range.start);
                self.selection(pane.pane_id()).range = Some(selection_range);
                self.selection(pane.pane_id()).rectangular = false;
            }
            SelectionMode::SemanticZone => {
                let selection_range = SelectionRange::zone_around(cursor, &**pane);

                self.selection(pane.pane_id()).origin = Some(selection_range.start);
                self.selection(pane.pane_id()).range = Some(selection_range);
                self.selection(pane.pane_id()).rectangular = false;
            }
            SelectionMode::Cell | SelectionMode::Block => {
                self.selection(pane.pane_id()).begin(cursor);
                self.selection(pane.pane_id()).rectangular = mode == SelectionMode::Block;
            }
        }

        self.selection(pane.pane_id()).seqno = pane.get_current_seqno();
        self.window.as_ref().unwrap().invalidate();
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn point(line: &Line, pixel: usize, mode: SelectionMode) -> SelectionCoordinate {
        const WIDTH: usize = 10;
        let column = pixel / WIDTH;
        let position = MousePosition {
            click: ClickPosition {
                column,
                row: 0,
                x_pixel_offset: (pixel % WIDTH) as isize,
                y_pixel_offset: 0,
            },
            stable_row: 0,
            columns: line.cell_at_column(column).unwrap().columns(),
        };
        SelectionCoordinate::x_y(position.selection_column(mode, WIDTH as isize), 0)
    }

    #[test]
    fn drag_across_graphemes() {
        let line: Line = "a日👩‍💻b".into();
        for mode in [SelectionMode::Cell, SelectionMode::Block] {
            let block = mode == SelectionMode::Block;
            let at = |pixel| point(&line, pixel, mode);
            assert_eq!(at(4).x, 0);
            assert_eq!(at(5).x, 1);
            assert_eq!(at(19).x, 1);
            assert_eq!(at(20).x, 3);
            assert_eq!(at(39).x, 3);
            assert_eq!(at(40).x, 5);
            assert!(SelectionRange::between_boundaries(at(5), at(19), block).is_none());
            for (start, end) in [(19, 40), (40, 19)] {
                let selection =
                    SelectionRange::between_boundaries(at(start), at(end), block).unwrap();
                let cols = selection.cols_for_row(0, block, &line);
                assert_eq!(cols, 1..5);
                assert_eq!(line.columns_as_str(cols), "日👩‍💻");
            }
        }
    }

    #[test]
    fn double_click_targets_the_word_on_both_halves() {
        let line: Line = "我的文档 next".into();
        let logical = mux::pane::LogicalLine {
            physical_lines: vec![line.clone()],
            logical: line.clone(),
            first_row: 0,
        };
        for pixel in 0..80 {
            let cursor = point(&line, pixel, SelectionMode::Word);
            let selection = SelectionRange::word_on_line(cursor, &logical, " ");
            let cols = selection.cols_for_row(0, false, &line);
            assert_eq!(cols, 0..8);
            assert_eq!(line.columns_as_str(cols), "我的文档");
        }
    }

    #[test]
    fn word_across_wrapped_rows() {
        let line = mux::pane::LogicalLine {
            physical_lines: vec!["a 日".into(), "本語 b".into()],
            logical: "a 日本語 b".into(),
            first_row: 0,
        };
        let cursor = point(&line.physical_lines[0], 39, SelectionMode::Word);
        let selection = SelectionRange::word_on_line(cursor, &line, " ");
        assert_eq!(
            selection.cols_for_row(0, false, &line.physical_lines[0]),
            2..usize::MAX
        );
        assert_eq!(
            selection.cols_for_row(1, false, &line.physical_lines[1]),
            0..4
        );
    }

    #[test]
    fn drag_to_start_of_next_line_excludes_that_line() {
        let line: Line = "👩‍💻".into();
        let a = SelectionCoordinate::x_y(0, 0);
        let b = SelectionCoordinate::x_y(0, 1);
        for (start, end) in [(a, b), (b, a)] {
            let selection = SelectionRange::between_boundaries(start, end, false).unwrap();
            assert_eq!(selection.cols_for_row(0, false, &line), 0..usize::MAX);
            assert_eq!(selection.cols_for_row(1, false, &line), 0..0);
            assert!(SelectionRange::between_boundaries(start, end, true).is_none());
        }
    }

    #[test]
    fn rectangle_includes_whole_cells_on_intermediate_rows() {
        let selection = SelectionRange::between_boundaries(
            SelectionCoordinate::x_y(4, 2),
            SelectionCoordinate::x_y(2, 0),
            true,
        )
        .unwrap();
        let ascii: Line = "abcdef".into();
        let wide: Line = "a日👩‍💻b".into();
        assert_eq!(selection.cols_for_row(0, true, &ascii), 2..4);
        let cols = selection.cols_for_row(1, true, &wide);
        assert_eq!(cols, 1..5);
        assert_eq!(wide.columns_as_str(cols.clone()), "日👩‍💻");
        assert_eq!(wide.columns_as_line(cols).as_str(), "日👩‍💻");
        assert_eq!(selection.cols_for_row(2, true, &ascii), 2..4);
        assert_eq!(selection.cols_for_row(3, true, &wide), 0..0);
    }
}
