use crate::term::BufWrite as _;

#[derive(Clone, Debug)]
pub struct Row {
    cells: Vec<crate::Cell>,
    wrapped: bool,
    // NEBULA PATCH: names the current contents, 0 since the last change. Every
    // method that changes a cell resets it, or calls one that does.
    stamp: u64,
    // NEBULA PATCH: blank cells at the end that `pack` took out of `cells`.
    packed: u16,
}

impl Row {
    pub fn new(cols: u16) -> Self {
        Self {
            cells: vec![crate::Cell::new(); usize::from(cols)],
            wrapped: false,
            stamp: 0,
            packed: 0,
        }
    }

    // NEBULA PATCH: most of a scrollback is blank row ends, 32 bytes a cell.
    /// Leave a blank row in place of this one and return this one for the
    /// scrollback, without the blank cells at its end. Only `unpack` may
    /// touch a row in that state.
    pub fn pack(&mut self) -> Self {
        let blank = crate::Cell::new();
        let end = self.cells.iter().rposition(|cell| *cell != blank);
        let kept = end.map_or(0, |end| end + 1);
        let packed = Self {
            cells: self.cells[..kept].to_vec(),
            wrapped: self.wrapped,
            stamp: self.stamp,
            // we limit the number of cols to a u16 (see Size)
            packed: (self.cells.len() - kept).try_into().unwrap(),
        };
        self.clear(crate::attrs::Attrs::default());
        packed
    }

    /// Put back the blank cells that `pack` left out.
    pub fn unpack(&mut self) {
        let cols = self.cells.len() + usize::from(self.packed);
        self.cells.resize(cols, crate::Cell::new());
        self.packed = 0;
    }

    /// The name of the current contents: `next` moves on and gives a new one
    /// when the row changed since the last call.
    pub fn stamp(&mut self, next: &mut u64) -> u64 {
        if self.stamp == 0 {
            *next += 1;
            self.stamp = *next;
        }
        self.stamp
    }

    pub fn as_slice(&self) -> &[crate::Cell] {
        &self.cells
    }

    fn cols(&self) -> u16 {
        self.cells
            .len()
            .try_into()
            // we limit the number of cols to a u16 (see Size)
            .unwrap()
    }

    pub fn clear(&mut self, attrs: crate::attrs::Attrs) {
        self.stamp = 0;
        for cell in &mut self.cells {
            cell.clear(attrs);
        }
        self.wrapped = false;
    }

    fn cells(&self) -> impl Iterator<Item = &crate::Cell> {
        self.cells.iter()
    }

    pub fn get(&self, col: u16) -> Option<&crate::Cell> {
        self.cells.get(usize::from(col))
    }

    pub fn get_mut(&mut self, col: u16) -> Option<&mut crate::Cell> {
        self.stamp = 0;
        self.cells.get_mut(usize::from(col))
    }

    pub fn insert(&mut self, i: u16, cell: crate::Cell) {
        self.stamp = 0;
        self.cells.insert(usize::from(i), cell);
        self.wrapped = false;
    }

    pub fn remove(&mut self, i: u16) {
        self.clear_wide(i);
        self.cells.remove(usize::from(i));
        self.wrapped = false;
    }

    pub fn erase(&mut self, i: u16, attrs: crate::attrs::Attrs) {
        let wide = self.cells[usize::from(i)].is_wide();
        self.clear_wide(i);
        self.cells[usize::from(i)].clear(attrs);
        if i == self.cols() - if wide { 2 } else { 1 } {
            self.wrapped = false;
        }
    }

    pub fn truncate(&mut self, len: u16) {
        self.stamp = 0;
        self.cells.truncate(usize::from(len));
        self.wrapped = false;
        if let Some(last_cell) = self.cells.last_mut() {
            if last_cell.is_wide() {
                last_cell.clear(*last_cell.attrs());
            }
        }
    }

    pub fn resize(&mut self, len: u16, cell: crate::Cell) {
        self.cells.resize(usize::from(len), cell);
        // NEBULA PATCH: upstream leaves half of a wide character it cuts, and
        // panics when that cell is written or erased.
        self.truncate(len);
    }

    // NEBULA PATCH: a resize leaves the rows of the scrollback as wide as
    // they were, so what a narrower screen shows of one can end in the middle
    // of a wide character.
    /// Blank a wide character of which `cols` columns show only half.
    pub fn blank_cut_wide(&mut self, cols: u16) {
        let last = cols.saturating_sub(1);
        if let Some(cell) = self.get(last).filter(|cell| cell.is_wide()) {
            self.erase(last, *cell.attrs());
        }
    }

    pub fn wrap(&mut self, wrap: bool) {
        self.stamp = 0;
        self.wrapped = wrap;
    }

    pub fn wrapped(&self) -> bool {
        self.wrapped
    }

    pub fn clear_wide(&mut self, col: u16) {
        self.stamp = 0;
        let cell = &self.cells[usize::from(col)];
        let other = if cell.is_wide() {
            &mut self.cells[usize::from(col + 1)]
        } else if cell.is_wide_continuation() {
            &mut self.cells[usize::from(col - 1)]
        } else {
            return;
        };
        other.clear(*other.attrs());
    }

    pub fn write_contents(
        &self,
        contents: &mut String,
        start: u16,
        width: u16,
        wrapping: bool,
    ) {
        let mut prev_was_wide = false;

        let mut prev_col = start;
        for (col, cell) in self
            .cells()
            .enumerate()
            .skip(usize::from(start))
            .take(usize::from(width))
        {
            if prev_was_wide {
                prev_was_wide = false;
                continue;
            }
            prev_was_wide = cell.is_wide();

            // we limit the number of cols to a u16 (see Size)
            let col: u16 = col.try_into().unwrap();
            if cell.has_contents() {
                for _ in 0..(col - prev_col) {
                    contents.push(' ');
                }
                prev_col += col - prev_col;

                contents.push_str(cell.contents());
                prev_col += if cell.is_wide() { 2 } else { 1 };
            }
        }
        if prev_col == start && wrapping {
            contents.push('\n');
        }
    }

    pub fn write_contents_formatted(
        &self,
        contents: &mut Vec<u8>,
        start: u16,
        width: u16,
        row: u16,
        wrapping: bool,
        prev_pos: Option<crate::grid::Pos>,
        prev_attrs: Option<crate::attrs::Attrs>,
    ) -> (crate::grid::Pos, crate::attrs::Attrs) {
        let mut prev_was_wide = false;
        let default_cell = crate::Cell::new();

        let mut prev_pos = prev_pos.unwrap_or_else(|| {
            if wrapping {
                crate::grid::Pos {
                    row: row - 1,
                    col: self.cols(),
                }
            } else {
                crate::grid::Pos { row, col: start }
            }
        });
        let mut prev_attrs = prev_attrs.unwrap_or_default();

        let first_cell = &self.cells[usize::from(start)];
        if wrapping && first_cell == &default_cell {
            let default_attrs = default_cell.attrs();
            if &prev_attrs != default_attrs {
                default_attrs.write_escape_code_diff(contents, &prev_attrs);
                prev_attrs = *default_attrs;
            }
            contents.push(b' ');
            crate::term::Backspace.write_buf(contents);
            crate::term::EraseChar::new(1).write_buf(contents);
            prev_pos = crate::grid::Pos { row, col: 0 };
        }

        let mut erase: Option<(u16, &crate::attrs::Attrs)> = None;
        for (col, cell) in self
            .cells()
            .enumerate()
            .skip(usize::from(start))
            .take(usize::from(width))
        {
            if prev_was_wide {
                prev_was_wide = false;
                continue;
            }
            prev_was_wide = cell.is_wide();

            // we limit the number of cols to a u16 (see Size)
            let col: u16 = col.try_into().unwrap();
            let pos = crate::grid::Pos { row, col };

            if let Some((prev_col, attrs)) = erase {
                if cell.has_contents() || cell.attrs() != attrs {
                    let new_pos = crate::grid::Pos { row, col: prev_col };
                    if wrapping
                        && prev_pos.row + 1 == new_pos.row
                        && prev_pos.col >= self.cols()
                    {
                        if new_pos.col > 0 {
                            contents.extend(
                                " ".repeat(usize::from(new_pos.col))
                                    .as_bytes(),
                            );
                        } else {
                            contents.extend(b" ");
                            crate::term::Backspace.write_buf(contents);
                        }
                    } else {
                        crate::term::MoveFromTo::new(prev_pos, new_pos)
                            .write_buf(contents);
                    }
                    prev_pos = new_pos;
                    if &prev_attrs != attrs {
                        attrs.write_escape_code_diff(contents, &prev_attrs);
                        prev_attrs = *attrs;
                    }
                    crate::term::EraseChar::new(pos.col - prev_col)
                        .write_buf(contents);
                    erase = None;
                }
            }

            if cell != &default_cell {
                let attrs = cell.attrs();
                if cell.has_contents() {
                    if pos != prev_pos {
                        if !wrapping
                            || prev_pos.row + 1 != pos.row
                            || prev_pos.col
                                < self.cols() - u16::from(cell.is_wide())
                            || pos.col != 0
                        {
                            crate::term::MoveFromTo::new(prev_pos, pos)
                                .write_buf(contents);
                        }
                        prev_pos = pos;
                    }

                    if &prev_attrs != attrs {
                        attrs.write_escape_code_diff(contents, &prev_attrs);
                        prev_attrs = *attrs;
                    }

                    prev_pos.col += if cell.is_wide() { 2 } else { 1 };
                    let cell_contents = cell.contents();
                    contents.extend(cell_contents.as_bytes());
                } else if erase.is_none() {
                    erase = Some((pos.col, attrs));
                }
            }
        }
        if let Some((prev_col, attrs)) = erase {
            let new_pos = crate::grid::Pos { row, col: prev_col };
            if wrapping
                && prev_pos.row + 1 == new_pos.row
                && prev_pos.col >= self.cols()
            {
                if new_pos.col > 0 {
                    contents.extend(
                        " ".repeat(usize::from(new_pos.col)).as_bytes(),
                    );
                } else {
                    contents.extend(b" ");
                    crate::term::Backspace.write_buf(contents);
                }
            } else {
                crate::term::MoveFromTo::new(prev_pos, new_pos)
                    .write_buf(contents);
            }
            prev_pos = new_pos;
            if &prev_attrs != attrs {
                attrs.write_escape_code_diff(contents, &prev_attrs);
                prev_attrs = *attrs;
            }
            crate::term::ClearRowForward.write_buf(contents);
        }

        (prev_pos, prev_attrs)
    }

    // while it's true that most of the logic in this is identical to
    // write_contents_formatted, i can't figure out how to break out the
    // common parts without making things noticeably slower.
    pub fn write_contents_diff(
        &self,
        contents: &mut Vec<u8>,
        prev: &Self,
        start: u16,
        width: u16,
        row: u16,
        wrapping: bool,
        prev_wrapping: bool,
        mut prev_pos: crate::grid::Pos,
        mut prev_attrs: crate::attrs::Attrs,
    ) -> (crate::grid::Pos, crate::attrs::Attrs) {
        let mut prev_was_wide = false;

        let first_cell = &self.cells[usize::from(start)];
        let prev_first_cell = &prev.cells[usize::from(start)];
        if wrapping
            && !prev_wrapping
            && first_cell == prev_first_cell
            && prev_pos.row + 1 == row
            && prev_pos.col
                >= self.cols() - u16::from(prev_first_cell.is_wide())
        {
            let first_cell_attrs = first_cell.attrs();
            if &prev_attrs != first_cell_attrs {
                first_cell_attrs
                    .write_escape_code_diff(contents, &prev_attrs);
                prev_attrs = *first_cell_attrs;
            }
            let mut cell_contents = prev_first_cell.contents();
            let need_erase = if cell_contents.is_empty() {
                cell_contents = " ";
                true
            } else {
                false
            };
            contents.extend(cell_contents.as_bytes());
            crate::term::Backspace.write_buf(contents);
            if prev_first_cell.is_wide() {
                crate::term::Backspace.write_buf(contents);
            }
            if need_erase {
                crate::term::EraseChar::new(1).write_buf(contents);
            }
            prev_pos = crate::grid::Pos { row, col: 0 };
        }

        let mut erase: Option<(u16, &crate::attrs::Attrs)> = None;
        for (col, (cell, prev_cell)) in self
            .cells()
            .zip(prev.cells())
            .enumerate()
            .skip(usize::from(start))
            .take(usize::from(width))
        {
            if prev_was_wide {
                prev_was_wide = false;
                continue;
            }
            prev_was_wide = cell.is_wide();

            // we limit the number of cols to a u16 (see Size)
            let col: u16 = col.try_into().unwrap();
            let pos = crate::grid::Pos { row, col };

            if let Some((prev_col, attrs)) = erase {
                if cell.has_contents() || cell.attrs() != attrs {
                    let new_pos = crate::grid::Pos { row, col: prev_col };
                    if wrapping
                        && prev_pos.row + 1 == new_pos.row
                        && prev_pos.col >= self.cols()
                    {
                        if new_pos.col > 0 {
                            contents.extend(
                                " ".repeat(usize::from(new_pos.col))
                                    .as_bytes(),
                            );
                        } else {
                            contents.extend(b" ");
                            crate::term::Backspace.write_buf(contents);
                        }
                    } else {
                        crate::term::MoveFromTo::new(prev_pos, new_pos)
                            .write_buf(contents);
                    }
                    prev_pos = new_pos;
                    if &prev_attrs != attrs {
                        attrs.write_escape_code_diff(contents, &prev_attrs);
                        prev_attrs = *attrs;
                    }
                    crate::term::EraseChar::new(pos.col - prev_col)
                        .write_buf(contents);
                    erase = None;
                }
            }

            if cell != prev_cell {
                let attrs = cell.attrs();
                if cell.has_contents() {
                    if pos != prev_pos {
                        if !wrapping
                            || prev_pos.row + 1 != pos.row
                            || prev_pos.col
                                < self.cols() - u16::from(cell.is_wide())
                            || pos.col != 0
                        {
                            crate::term::MoveFromTo::new(prev_pos, pos)
                                .write_buf(contents);
                        }
                        prev_pos = pos;
                    }

                    if &prev_attrs != attrs {
                        attrs.write_escape_code_diff(contents, &prev_attrs);
                        prev_attrs = *attrs;
                    }

                    prev_pos.col += if cell.is_wide() { 2 } else { 1 };
                    contents.extend(cell.contents().as_bytes());
                } else if erase.is_none() {
                    erase = Some((pos.col, attrs));
                }
            }
        }
        if let Some((prev_col, attrs)) = erase {
            let new_pos = crate::grid::Pos { row, col: prev_col };
            if wrapping
                && prev_pos.row + 1 == new_pos.row
                && prev_pos.col >= self.cols()
            {
                if new_pos.col > 0 {
                    contents.extend(
                        " ".repeat(usize::from(new_pos.col)).as_bytes(),
                    );
                } else {
                    contents.extend(b" ");
                    crate::term::Backspace.write_buf(contents);
                }
            } else {
                crate::term::MoveFromTo::new(prev_pos, new_pos)
                    .write_buf(contents);
            }
            prev_pos = new_pos;
            if &prev_attrs != attrs {
                attrs.write_escape_code_diff(contents, &prev_attrs);
                prev_attrs = *attrs;
            }
            crate::term::ClearRowForward.write_buf(contents);
        }

        // if this row is going from wrapped to not wrapped, we need to erase
        // and redraw the last character to break wrapping. if this row is
        // wrapped, we need to redraw the last character without erasing it to
        // position the cursor after the end of the line correctly so that
        // drawing the next line can just start writing and be wrapped.
        if (!self.wrapped && prev.wrapped) || (!prev.wrapped && self.wrapped)
        {
            let end_pos = if self.cells[usize::from(self.cols() - 1)]
                .is_wide_continuation()
            {
                crate::grid::Pos {
                    row,
                    col: self.cols() - 2,
                }
            } else {
                crate::grid::Pos {
                    row,
                    col: self.cols() - 1,
                }
            };
            crate::term::MoveFromTo::new(prev_pos, end_pos)
                .write_buf(contents);
            prev_pos = end_pos;
            if !self.wrapped {
                crate::term::EraseChar::new(1).write_buf(contents);
            }
            let end_cell = &self.cells[usize::from(end_pos.col)];
            if end_cell.has_contents() {
                let attrs = end_cell.attrs();
                if &prev_attrs != attrs {
                    attrs.write_escape_code_diff(contents, &prev_attrs);
                    prev_attrs = *attrs;
                }
                contents.extend(end_cell.contents().as_bytes());
                prev_pos.col += if end_cell.is_wide() { 2 } else { 1 };
            }
        }

        (prev_pos, prev_attrs)
    }
}

#[cfg(test)]
mod tests {
    use super::Row;
    use crate::attrs::Attrs;

    /// Every change gives a row that has a name a new one.
    #[track_caller]
    fn renames(change: impl FnOnce(&mut Row)) {
        let mut row = Row::new(6);
        row.cells[0].set('x', Attrs::default());
        row.cells[1].set('漢', Attrs::default());
        row.cells[2].set_wide_continuation(true);
        let mut next = 0;
        let before = row.stamp(&mut next);
        assert_eq!(row.stamp(&mut next), before);
        change(&mut row);
        assert_ne!(row.stamp(&mut next), before);
    }

    #[test]
    fn a_cleared_row_is_renamed() {
        renames(|row| row.clear(Attrs::default()));
    }

    #[test]
    fn a_row_that_lent_a_cell_is_renamed() {
        renames(|row| row.get_mut(0).unwrap().set('y', Attrs::default()));
    }

    #[test]
    fn a_row_with_an_inserted_cell_is_renamed() {
        renames(|row| row.insert(0, crate::Cell::new()));
    }

    #[test]
    fn a_row_without_a_removed_cell_is_renamed() {
        renames(|row| row.remove(0));
    }

    #[test]
    fn a_row_with_an_erased_cell_is_renamed() {
        renames(|row| row.erase(0, Attrs::default()));
    }

    #[test]
    fn a_truncated_row_is_renamed() {
        renames(|row| row.truncate(1));
    }

    #[test]
    fn a_resized_row_is_renamed() {
        renames(|row| row.resize(1, crate::Cell::new()));
        renames(|row| row.resize(9, crate::Cell::new()));
    }

    #[test]
    fn a_row_that_wraps_is_renamed() {
        renames(|row| row.wrap(true));
    }

    #[test]
    fn a_row_with_half_a_wide_character_cleared_is_renamed() {
        renames(|row| row.clear_wide(1));
        renames(|row| row.clear_wide(2));
    }

    #[test]
    fn a_resize_blanks_a_wide_character_it_cuts() {
        for tail in ["\x1b[1;4Hx", "\x1b[1;4H\x1b[K", "\x1b[1;4H\x1b[P"] {
            for alternate in ["", "\x1b[?1049h\x1b[H"] {
                let mut parser = crate::Parser::new(2, 5, 0);
                parser.process(format!("{alternate}abc漢").as_bytes());
                parser.screen_mut().set_size(2, 4);
                let cut = parser.screen().cell(0, 3).unwrap();
                assert!(!cut.is_wide() && !cut.has_contents());
                assert_eq!(parser.screen().contents(), "abc");
                parser.process(tail.as_bytes());
            }
        }
    }

    #[test]
    fn a_resize_blanks_a_wide_character_it_cuts_in_the_other_grid() {
        let mut parser = crate::Parser::new(2, 5, 0);
        parser.process("abc漢\x1b[?1049h".as_bytes());
        parser.screen_mut().set_size(2, 4);
        parser.process(b"\x1b[?1049l\x1b[1;4Hx");
        assert_eq!(parser.screen().contents(), "abcx");
    }

    #[test]
    fn a_resize_blanks_a_wide_character_it_cuts_in_the_scrollback() {
        // Narrower at once, and by way of a width that cuts nothing.
        for widths in [&[4][..], &[3, 4]] {
            let mut parser = crate::Parser::new(2, 7, 9);
            parser.process("abc漢z\r\n1\r\n2\r\n3".as_bytes());
            for width in widths {
                parser.screen_mut().set_size(2, *width);
            }
            parser.screen_mut().set_scrollback(9);
            let cut = parser.screen().cell(0, 3).unwrap();
            assert!(!cut.is_wide() && !cut.has_contents());
            assert_eq!(parser.screen().contents(), "abc\n1");
        }
    }
}
