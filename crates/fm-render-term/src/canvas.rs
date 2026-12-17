//! Sub-cell pixel canvas for terminal rendering.
//!
//! Supports three sub-cell modes:
//! - Braille (2x4): Highest resolution using Unicode Braille characters (U+2800-U+28FF)
//! - Block (2x2): Quarter block characters (U+2596-U+259F)
//! - HalfBlock (1x2): Half block characters (▀▄█ )

use fm_core::MermaidRenderMode;

/// Integer line geometry with random access to its original raster steps.
///
/// Clipping the geometric endpoints and restarting Bresenham changes its rounding phase. Instead,
/// skip directly to the original steps whose major coordinate is in the viewport. Every visit then
/// costs at most one viewport width or height, even when either endpoint is at an integer limit.
#[derive(Clone, Copy)]
pub(crate) struct RasterLine {
    start: (i128, i128),
    delta: (i128, i128),
}

impl RasterLine {
    pub(crate) fn signed(x0: isize, y0: isize, x1: isize, y1: isize) -> Self {
        Self {
            start: (x0 as i128, y0 as i128),
            delta: (x1 as i128 - x0 as i128, y1 as i128 - y0 as i128),
        }
    }

    pub(crate) fn unsigned(x0: usize, y0: usize, x1: usize, y1: usize) -> Self {
        Self {
            start: (x0 as i128, y0 as i128),
            delta: (x1 as i128 - x0 as i128, y1 as i128 - y0 as i128),
        }
    }

    pub(crate) const fn delta(self) -> (i128, i128) {
        self.delta
    }

    pub(crate) fn steps(self) -> u128 {
        self.delta.0.unsigned_abs().max(self.delta.1.unsigned_abs())
    }

    /// Inclusive original-step range whose major coordinate can reach the viewport.
    pub(crate) fn clipped_steps(self, width: usize, height: usize) -> Option<(u128, u128)> {
        if width == 0 || height == 0 {
            return None;
        }
        let (start, delta, extent) = if self.delta.0.abs() >= self.delta.1.abs() {
            (self.start.0, self.delta.0, width)
        } else {
            (self.start.1, self.delta.1, height)
        };
        let last_cell = (extent - 1) as i128;
        let (first, last) = if delta >= 0 {
            (-start, last_cell - start)
        } else {
            (start - last_cell, start)
        };
        let first = first.max(0);
        let last = last.min(self.steps() as i128);
        (first <= last).then_some((first as u128, last as u128))
    }

    /// Truncating interpolation used for the original dash endpoints, before rasterization.
    pub(crate) fn interpolate(self, step: u128) -> (i128, i128) {
        let steps = self.steps();
        if steps == 0 {
            return self.start;
        }
        let offset = |delta: i128| (delta.unsigned_abs() * step / steps) as i128 * delta.signum();
        (
            self.start.0 + offset(self.delta.0),
            self.start.1 + offset(self.delta.1),
        )
    }

    pub(crate) fn visit(self, width: usize, height: usize, mut pixel: impl FnMut(usize, usize)) {
        let Some((first, last)) = self.clipped_steps(width, height) else {
            return;
        };
        let steps = self.steps();
        for step in first..=last {
            // The original Bresenham loop rounds a half-step toward the destination. Both
            // factors are at most usize::MAX; widening before multiplication also covers a line
            // spanning isize::MIN..=isize::MAX without overflowing the signed error accumulator.
            let offset = |delta: i128| {
                (delta.unsigned_abs() * step + steps / 2)
                    .checked_div(steps)
                    .unwrap_or(0) as i128
                    * delta.signum()
            };
            let x = self.start.0 + offset(self.delta.0);
            let y = self.start.1 + offset(self.delta.1);
            if x >= 0 && y >= 0 && x < width as i128 && y < height as i128 {
                pixel(x as usize, y as usize);
            }
        }
    }
}

/// A pixel-level canvas that maps to terminal cells.
#[derive(Debug, Clone)]
pub struct Canvas {
    /// Fused pixel + generation buffer: `cell_gen[i] == generation` iff the pixel is set THIS
    /// generation (0 = unset / never touched). This unifies the old `pixels: Vec<bool>` +
    /// `pixel_gen: Vec<u32>` — a set/get touched BOTH (two separate allocations / cache lines) even
    /// though `pixels[i]` was only meaningful when `pixel_gen[i] == generation`. Now one read/write per
    /// pixel op. Byte-identical: set writes `generation`, unset writes 0, get is `== generation`
    /// (`generation` is never 0 — starts at 1, `clear` wraps to 1 — so 0 always reads as unset).
    cell_gen: Vec<u32>,
    /// Width in pixels.
    pixel_width: usize,
    /// Height in pixels.
    pixel_height: usize,
    /// Width in terminal cells.
    cell_width: usize,
    /// Height in terminal cells.
    cell_height: usize,
    /// Render mode determining sub-cell resolution.
    mode: MermaidRenderMode,
    /// Generation counter for O(1) clear.
    generation: u32,
    /// Optional per-cell paint ownership tags (empty when style tracking is disabled).
    cell_tags: Vec<u32>,
    /// Active paint tag stamped onto touched cells when style tracking is enabled.
    active_tag: u32,
}

impl Canvas {
    /// Create a new canvas with the given cell dimensions.
    #[must_use]
    pub fn new(cell_width: usize, cell_height: usize, mode: MermaidRenderMode) -> Self {
        let (mult_x, mult_y) = subcell_multiplier(mode);
        let pixel_width = cell_width.saturating_mul(mult_x);
        let pixel_height = cell_height.saturating_mul(mult_y);
        let size = pixel_width.saturating_mul(pixel_height);

        Self {
            cell_gen: vec![0; size],
            pixel_width,
            pixel_height,
            cell_width,
            cell_height,
            mode,
            generation: 1,
            cell_tags: Vec::new(),
            active_tag: 0,
        }
    }

    /// Enable per-cell paint ownership tracking for styled terminal rendering.
    pub fn enable_style_tracking(&mut self) {
        let len = self.cell_width.saturating_mul(self.cell_height);
        if self.cell_tags.len() != len {
            self.cell_tags = vec![0; len];
        } else {
            self.cell_tags.fill(0);
        }
    }

    /// Set the active paint ownership tag stamped onto cells touched by subsequent draw calls.
    pub fn set_paint_tag(&mut self, tag: u32) {
        self.active_tag = tag;
    }

    /// Read the last paint ownership tag that touched `(cell_x, cell_y)`, or `0` if untagged.
    #[must_use]
    pub fn cell_tag(&self, cell_x: usize, cell_y: usize) -> u32 {
        if self.cell_tags.is_empty() || cell_x >= self.cell_width || cell_y >= self.cell_height {
            return 0;
        }
        self.cell_tags[cell_y * self.cell_width + cell_x]
    }

    #[inline]
    fn stamp_pixel_tag(&mut self, px: usize, py: usize) {
        if self.cell_tags.is_empty() || self.active_tag == 0 {
            return;
        }
        let (mult_x, mult_y) = subcell_multiplier(self.mode);
        let cx = px / mult_x;
        let cy = py / mult_y;
        if cx < self.cell_width && cy < self.cell_height {
            self.cell_tags[cy * self.cell_width + cx] = self.active_tag;
        }
    }

    /// Clear the canvas (O(1) using generation counter).
    pub fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            // Wrapped around, need to reset everything.
            self.generation = 1;
            self.cell_gen.fill(0);
        }
        if !self.cell_tags.is_empty() {
            self.cell_tags.fill(0);
        }
    }

    /// Get the pixel dimensions.
    #[must_use]
    pub const fn pixel_dimensions(&self) -> (usize, usize) {
        (self.pixel_width, self.pixel_height)
    }

    /// Get the cell dimensions.
    #[must_use]
    pub const fn cell_dimensions(&self) -> (usize, usize) {
        (self.cell_width, self.cell_height)
    }

    /// Set a pixel at (x, y).
    pub fn set_pixel(&mut self, x: usize, y: usize) {
        if let Some(index) = self.pixel_index(x, y) {
            self.cell_gen[index] = self.generation;
            self.stamp_pixel_tag(x, y);
        }
    }

    /// Unset a pixel at (x, y).
    pub fn unset_pixel(&mut self, x: usize, y: usize) {
        if let Some(index) = self.pixel_index(x, y) {
            // 0 reads as unset for any `generation >= 1`; matches the old `pixels[i]=false` result
            // (the old `pixel_gen[i]=generation` write was unobservable — `get` returned false anyway).
            self.cell_gen[index] = 0;
            if !self.cell_tags.is_empty() {
                let (mult_x, mult_y) = subcell_multiplier(self.mode);
                let cx = x / mult_x;
                let cy = y / mult_y;
                if cx < self.cell_width && cy < self.cell_height {
                    let any_set = (0..mult_y).any(|dy| {
                        (0..mult_x).any(|dx| self.get_pixel(cx * mult_x + dx, cy * mult_y + dy))
                    });
                    if !any_set {
                        self.cell_tags[cy * self.cell_width + cx] = 0;
                    }
                }
            }
        }
    }

    /// Get the value of a pixel at (x, y).
    #[must_use]
    pub fn get_pixel(&self, x: usize, y: usize) -> bool {
        self.pixel_index(x, y)
            .map(|index| self.pixel_set_at(index))
            .unwrap_or(false)
    }

    /// Whether the pixel at a KNOWN-valid buffer `index` is set this generation. The caller must have
    /// established `index < cell_gen.len()` (e.g. from a cell wholly inside the pixel grid); this is the
    /// body of [`get_pixel`] without the per-call `pixel_index` bounds-check + multiply + `Option`, so a
    /// cell renderer that reads several fixed-offset sub-pixels off one precomputed base index skips that
    /// recompute per sub-pixel. Byte-identical to `get_pixel(x, y)` for the in-bounds `(x, y)` that maps
    /// to `index`.
    #[inline]
    fn pixel_set_at(&self, index: usize) -> bool {
        self.cell_gen[index] == self.generation
    }

    /// Draw a line from (x0, y0) to (x1, y1) using Bresenham's algorithm.
    pub fn draw_line(&mut self, x0: isize, y0: isize, x1: isize, y1: isize) {
        // Axis-aligned fast paths. Rect outlines (`draw_rect`) and orthogonal connector segments are
        // horizontal or vertical, and Bresenham's per-pixel `set_pixel` recomputes `pixel_index`
        // (bounds check + multiply + `Option`) and stamps two buffers on every step. A horizontal run has
        // CONTIGUOUS indices, so one `fill(true)`/`fill(generation)` replaces the whole loop; a vertical
        // run has a fixed `pixel_width` stride, so the index increments with no per-pixel multiply.
        // Byte-identical to the Bresenham path: it sets exactly the same in-bounds pixel set (0≤x<width,
        // 0≤y<height, endpoints inclusive — pixel order is irrelevant to the final buffer) with the same
        // `true` + `generation` stamp.
        if y0 == y1 {
            if y0 >= 0 && (y0 as usize) < self.pixel_height {
                let x_lo = x0.min(x1).max(0);
                let x_hi = x0.max(x1).min(self.pixel_width as isize - 1);
                if x_lo <= x_hi {
                    let base = (y0 as usize) * self.pixel_width;
                    let lo = base + x_lo as usize;
                    let hi = base + x_hi as usize;
                    self.cell_gen[lo..=hi].fill(self.generation);
                    if !self.cell_tags.is_empty() && self.active_tag != 0 {
                        let (mult_x, mult_y) = subcell_multiplier(self.mode);
                        let cy = (y0 as usize) / mult_y;
                        let cx_lo = (x_lo as usize) / mult_x;
                        let cx_hi =
                            ((x_hi as usize) / mult_x).min(self.cell_width.saturating_sub(1));
                        if cy < self.cell_height && cx_lo <= cx_hi {
                            let row = cy * self.cell_width;
                            self.cell_tags[row + cx_lo..=row + cx_hi].fill(self.active_tag);
                        }
                    }
                }
            }
            return;
        }
        if x0 == x1 {
            if x0 >= 0 && (x0 as usize) < self.pixel_width {
                let y_lo = y0.min(y1).max(0);
                let y_hi = y0.max(y1).min(self.pixel_height as isize - 1);
                if y_lo <= y_hi {
                    let x = x0 as usize;
                    let mut index = (y_lo as usize) * self.pixel_width + x;
                    for _ in y_lo..=y_hi {
                        self.cell_gen[index] = self.generation;
                        index += self.pixel_width;
                    }
                    if !self.cell_tags.is_empty() && self.active_tag != 0 {
                        let (mult_x, mult_y) = subcell_multiplier(self.mode);
                        let cx = x / mult_x;
                        let cy_lo = (y_lo as usize) / mult_y;
                        let cy_hi =
                            ((y_hi as usize) / mult_y).min(self.cell_height.saturating_sub(1));
                        if cx < self.cell_width && cy_lo <= cy_hi {
                            for cy in cy_lo..=cy_hi {
                                self.cell_tags[cy * self.cell_width + cx] = self.active_tag;
                            }
                        }
                    }
                }
            }
            return;
        }

        RasterLine::signed(x0, y0, x1, y1).visit(self.pixel_width, self.pixel_height, |x, y| {
            self.set_pixel(x, y)
        });
    }

    /// Draw a rectangle outline.
    pub fn draw_rect(&mut self, x: usize, y: usize, width: usize, height: usize) {
        if width == 0 || height == 0 {
            return;
        }

        let x0 = x as isize;
        let y0 = y as isize;
        let x1 = (x + width - 1) as isize;
        let y1 = (y + height - 1) as isize;

        self.draw_line(x0, y0, x1, y0); // Top
        self.draw_line(x0, y1, x1, y1); // Bottom
        self.draw_line(x0, y0, x0, y1); // Left
        self.draw_line(x1, y0, x1, y1); // Right
    }

    /// Fill a rectangle.
    pub fn fill_rect(&mut self, x: usize, y: usize, width: usize, height: usize) {
        for dy in 0..height {
            for dx in 0..width {
                self.set_pixel(x + dx, y + dy);
            }
        }
    }

    /// Draw a circle outline using midpoint algorithm.
    pub fn draw_circle(&mut self, cx: isize, cy: isize, radius: isize) {
        if radius <= 0 {
            if radius == 0 && cx >= 0 && cy >= 0 {
                self.set_pixel(cx as usize, cy as usize);
            }
            return;
        }

        let mut x = radius;
        let mut y = 0_isize;
        let mut err = 1 - radius;

        while x >= y {
            self.set_circle_octants(cx, cy, x, y);
            y += 1;
            if err < 0 {
                err += 2 * y + 1;
            } else {
                x -= 1;
                err += 2 * (y - x) + 1;
            }
        }
    }

    fn set_circle_octants(&mut self, cx: isize, cy: isize, x: isize, y: isize) {
        let points = [
            (cx + x, cy + y),
            (cx - x, cy + y),
            (cx + x, cy - y),
            (cx - x, cy - y),
            (cx + y, cy + x),
            (cx - y, cy + x),
            (cx + y, cy - x),
            (cx - y, cy - x),
        ];
        for (px, py) in points {
            if px >= 0 && py >= 0 {
                self.set_pixel(px as usize, py as usize);
            }
        }
    }

    /// Fill a circle.
    pub fn fill_circle(&mut self, cx: isize, cy: isize, radius: isize) {
        if radius <= 0 {
            if radius == 0 && cx >= 0 && cy >= 0 {
                self.set_pixel(cx as usize, cy as usize);
            }
            return;
        }

        for dy in -radius..=radius {
            for dx in -radius..=radius {
                if dx * dx + dy * dy <= radius * radius {
                    let px = cx + dx;
                    let py = cy + dy;
                    if px >= 0 && py >= 0 {
                        self.set_pixel(px as usize, py as usize);
                    }
                }
            }
        }
    }

    /// Draw a circle after independent horizontal and vertical scaling.
    /// Both axis scans keep steep and shallow parts of the outline connected.
    pub fn draw_ellipse(&mut self, cx: isize, cy: isize, radius_x: isize, radius_y: isize) {
        if radius_x < 0 || radius_y < 0 {
            return;
        }
        if radius_x == radius_y {
            self.draw_circle(cx, cy, radius_x);
            return;
        }
        if radius_x == 0 || radius_y == 0 {
            self.draw_line(cx - radius_x, cy - radius_y, cx + radius_x, cy + radius_y);
            return;
        }
        let mut plot = |x, y| {
            for (px, py) in [
                (cx + x, cy + y),
                (cx - x, cy + y),
                (cx + x, cy - y),
                (cx - x, cy - y),
            ] {
                if px >= 0 && py >= 0 {
                    self.set_pixel(px as usize, py as usize);
                }
            }
        };
        for y in 0..=radius_y {
            let ratio = y as f64 / radius_y as f64;
            let x = (radius_x as f64 * (1.0 - ratio * ratio).max(0.0).sqrt()).round() as isize;
            plot(x, y);
        }
        for x in 0..=radius_x {
            let ratio = x as f64 / radius_x as f64;
            let y = (radius_y as f64 * (1.0 - ratio * ratio).max(0.0).sqrt()).round() as isize;
            plot(x, y);
        }
    }

    /// Fill a circle after independent horizontal and vertical scaling.
    pub fn fill_ellipse(&mut self, cx: isize, cy: isize, radius_x: isize, radius_y: isize) {
        if radius_x < 0 || radius_y < 0 {
            return;
        }
        if radius_x == radius_y {
            self.fill_circle(cx, cy, radius_x);
            return;
        }
        if radius_x == 0 || radius_y == 0 {
            self.draw_line(cx - radius_x, cy - radius_y, cx + radius_x, cy + radius_y);
            return;
        }
        for y in -radius_y..=radius_y {
            let ratio = y as f64 / radius_y as f64;
            let x = (radius_x as f64 * (1.0 - ratio * ratio).max(0.0).sqrt()) as isize;
            self.draw_line(cx - x, cy + y, cx + x, cy + y);
        }
    }

    /// Render the canvas to a string of terminal characters.
    #[must_use]
    pub fn render(&self) -> String {
        let mut output = String::with_capacity(self.cell_width * self.cell_height * 4);

        for cell_y in 0..self.cell_height {
            if cell_y > 0 {
                output.push('\n');
            }
            for cell_x in 0..self.cell_width {
                let ch = self.render_cell(cell_x, cell_y);
                output.push(ch);
            }
        }

        output
    }

    /// Render each cell's character into a `cell_height × cell_width` grid of `char`s. This is what the
    /// label overlay needs (it indexes `grid[row][col]` to stamp label chars), so producing the grid
    /// directly lets the caller skip the [`render`] → `String` → `str::lines().chars().collect()` round
    /// trip — one fewer full encode (per-cell `String::push` + `encode_utf8`) and decode of the whole
    /// output. Byte-identical to `render().lines().map(|l| l.chars().collect()).collect()`: every row
    /// holds exactly this canvas's `cell_width` cells in `render`'s column order (no inter-row `\n`, which
    /// `lines()` strips anyway).
    #[must_use]
    pub fn render_char_grid(&self) -> Vec<Vec<char>> {
        let mut grid = Vec::with_capacity(self.cell_height);
        for cell_y in 0..self.cell_height {
            let mut row = Vec::with_capacity(self.cell_width);
            for cell_x in 0..self.cell_width {
                row.push(self.render_cell(cell_x, cell_y));
            }
            grid.push(row);
        }
        grid
    }

    /// Render a single cell to its character.
    #[must_use]
    fn render_cell(&self, cell_x: usize, cell_y: usize) -> char {
        match self.mode {
            MermaidRenderMode::Braille => self.render_braille_cell(cell_x, cell_y),
            MermaidRenderMode::Block => self.render_block_cell(cell_x, cell_y),
            MermaidRenderMode::HalfBlock => self.render_halfblock_cell(cell_x, cell_y),
            MermaidRenderMode::CellOnly | MermaidRenderMode::Auto => {
                if self.get_pixel(cell_x, cell_y) {
                    '█'
                } else {
                    ' '
                }
            }
        }
    }

    /// Render a 2x4 pixel block as a Braille character.
    fn render_braille_cell(&self, cell_x: usize, cell_y: usize) -> char {
        // Braille dot pattern:
        // 0 3
        // 1 4
        // 2 5
        // 6 7
        let px = cell_x * 2;
        let py = cell_y * 4;

        let mut code_point = 0x2800_u32; // Unicode Braille base

        // Fast path: the whole 2x4 sub-pixel block is inside the grid, so compute the base index ONCE
        // and read the 8 dots by fixed offset (`base + row*width + col`) instead of 8 `get_pixel` calls,
        // each of which recomputes `pixel_index` (bounds check + `y*width+x` multiply + `Option`). This
        // is the default (Braille) render mode, called once per output cell. Byte-identical: every
        // `pixel_set_at(base + r*w + c)` equals `get_pixel(px+c, py+r)` because the gate guarantees each
        // `(px+c, py+r)` is in bounds and maps to exactly that index.
        if px + 1 < self.pixel_width && py + 3 < self.pixel_height {
            let w = self.pixel_width;
            let base = py * w + px;
            let cur_gen = self.generation;
            // Slice `cell_gen` ONCE over the cell's `[base, base + 3w + 1]` span (the maximum dot index),
            // then read the 8 dots by relative offset. Each offset is `<= 3w + 1 == cell.len() - 1`, so the
            // compiler proves every `cell[offset]` in-bounds from the single slice length and drops the
            // per-dot bounds check that the 8 `pixel_set_at` calls each paid (it was not inlined — a
            // separate ~13% frame). Byte-identical: `cell[o] == gen` == `pixel_set_at(base + o)`.
            let cell = &self.cell_gen[base..=base + 3 * w + 1];
            if cell[0] == cur_gen {
                code_point |= 0x01;
            } // Dot 1 (px, py)
            if cell[w] == cur_gen {
                code_point |= 0x02;
            } // Dot 2 (px, py+1)
            if cell[2 * w] == cur_gen {
                code_point |= 0x04;
            } // Dot 3 (px, py+2)
            if cell[1] == cur_gen {
                code_point |= 0x08;
            } // Dot 4 (px+1, py)
            if cell[w + 1] == cur_gen {
                code_point |= 0x10;
            } // Dot 5 (px+1, py+1)
            if cell[2 * w + 1] == cur_gen {
                code_point |= 0x20;
            } // Dot 6 (px+1, py+2)
            if cell[3 * w] == cur_gen {
                code_point |= 0x40;
            } // Dot 7 (px, py+3)
            if cell[3 * w + 1] == cur_gen {
                code_point |= 0x80;
            } // Dot 8 (px+1, py+3)
        } else {
            // Edge cell: bounds-safe per-pixel reads (unchanged).
            if self.get_pixel(px, py) {
                code_point |= 0x01;
            }
            if self.get_pixel(px, py + 1) {
                code_point |= 0x02;
            }
            if self.get_pixel(px, py + 2) {
                code_point |= 0x04;
            }
            if self.get_pixel(px + 1, py) {
                code_point |= 0x08;
            }
            if self.get_pixel(px + 1, py + 1) {
                code_point |= 0x10;
            }
            if self.get_pixel(px + 1, py + 2) {
                code_point |= 0x20;
            }
            if self.get_pixel(px, py + 3) {
                code_point |= 0x40;
            }
            if self.get_pixel(px + 1, py + 3) {
                code_point |= 0x80;
            }
        }

        char::from_u32(code_point).unwrap_or(' ')
    }

    /// Render a 2x2 pixel block as a quarter block character.
    fn render_block_cell(&self, cell_x: usize, cell_y: usize) -> char {
        let px = cell_x * 2;
        let py = cell_y * 2;

        let tl = self.get_pixel(px, py);
        let tr = self.get_pixel(px + 1, py);
        let bl = self.get_pixel(px, py + 1);
        let br = self.get_pixel(px + 1, py + 1);

        match (tl, tr, bl, br) {
            (false, false, false, false) => ' ',
            (true, false, false, false) => '▘',
            (false, true, false, false) => '▝',
            (true, true, false, false) => '▀',
            (false, false, true, false) => '▖',
            (true, false, true, false) => '▌',
            (false, true, true, false) => '▞',
            (true, true, true, false) => '▛',
            (false, false, false, true) => '▗',
            (true, false, false, true) => '▚',
            (false, true, false, true) => '▐',
            (true, true, false, true) => '▜',
            (false, false, true, true) => '▄',
            (true, false, true, true) => '▙',
            (false, true, true, true) => '▟',
            (true, true, true, true) => '█',
        }
    }

    /// Render a 1x2 pixel block as a half block character.
    fn render_halfblock_cell(&self, cell_x: usize, cell_y: usize) -> char {
        let py = cell_y * 2;

        let top = self.get_pixel(cell_x, py);
        let bottom = self.get_pixel(cell_x, py + 1);

        match (top, bottom) {
            (false, false) => ' ',
            (true, false) => '▀',
            (false, true) => '▄',
            (true, true) => '█',
        }
    }

    fn pixel_index(&self, x: usize, y: usize) -> Option<usize> {
        if x < self.pixel_width && y < self.pixel_height {
            Some(y * self.pixel_width + x)
        } else {
            None
        }
    }
}

/// Get the sub-cell multiplier for a render mode.
#[must_use]
pub const fn subcell_multiplier(mode: MermaidRenderMode) -> (usize, usize) {
    match mode {
        MermaidRenderMode::Braille => (2, 4),
        MermaidRenderMode::Block => (2, 2),
        MermaidRenderMode::HalfBlock => (1, 2),
        MermaidRenderMode::CellOnly | MermaidRenderMode::Auto => (1, 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_canvas_starts_empty() {
        let canvas = Canvas::new(10, 5, MermaidRenderMode::Braille);
        assert_eq!(canvas.pixel_dimensions(), (20, 20));
        assert_eq!(canvas.cell_dimensions(), (10, 5));
        assert!(!canvas.get_pixel(0, 0));
    }

    #[test]
    fn set_and_get_pixel() {
        let mut canvas = Canvas::new(10, 5, MermaidRenderMode::Braille);
        canvas.set_pixel(5, 10);
        assert!(canvas.get_pixel(5, 10));
        assert!(!canvas.get_pixel(5, 11));
    }

    #[test]
    fn clear_resets_pixels() {
        let mut canvas = Canvas::new(10, 5, MermaidRenderMode::Braille);
        canvas.set_pixel(5, 10);
        canvas.clear();
        assert!(!canvas.get_pixel(5, 10));
    }

    #[test]
    fn collapsed_and_clipped_ellipses_remain_visible() {
        for (rx, ry) in [(0, 0), (0, 4), (4, 0)] {
            let mut outline = Canvas::new(20, 20, MermaidRenderMode::CellOnly);
            let mut filled = outline.clone();
            outline.draw_ellipse(8, 8, rx, ry);
            filled.fill_ellipse(8, 8, rx, ry);
            for y in 0..20 {
                for x in 0..20 {
                    let expected = (8 - rx..=8 + rx).contains(&(x as isize))
                        && (8 - ry..=8 + ry).contains(&(y as isize));
                    assert_eq!(outline.get_pixel(x, y), expected);
                    assert_eq!(filled.get_pixel(x, y), expected);
                }
            }
        }
        let mut clipped = Canvas::new(8, 8, MermaidRenderMode::CellOnly);
        clipped.draw_ellipse(-2, 3, 4, 2);
        assert!(clipped.get_pixel(2, 3));
        clipped.fill_ellipse(-2, 3, 4, 2);
        assert!(clipped.get_pixel(0, 3));
    }

    #[test]
    fn draw_line_horizontal() {
        let mut canvas = Canvas::new(10, 5, MermaidRenderMode::CellOnly);
        canvas.draw_line(0, 0, 5, 0);
        for x in 0..=5 {
            assert!(canvas.get_pixel(x, 0), "pixel ({x}, 0) should be set");
        }
        assert!(!canvas.get_pixel(6, 0));
    }

    #[test]
    fn draw_line_diagonal() {
        let mut canvas = Canvas::new(10, 10, MermaidRenderMode::CellOnly);
        canvas.draw_line(0, 0, 5, 5);
        // Bresenham should hit all diagonal pixels
        for i in 0..=5 {
            assert!(canvas.get_pixel(i, i), "pixel ({i}, {i}) should be set");
        }
    }

    /// Small-coordinate reference: rasterize the whole segment, then crop the resulting pixels.
    /// This intentionally uses the step-by-step error accumulator rather than RasterLine's jumps.
    fn reference_line(
        (mut x, mut y): (isize, isize),
        (x1, y1): (isize, isize),
        width: usize,
        height: usize,
    ) -> Vec<bool> {
        let mut pixels = vec![false; width * height];
        let dx = (x1 - x).abs();
        let dy = -(y1 - y).abs();
        let sx = if x < x1 { 1 } else { -1 };
        let sy = if y < y1 { 1 } else { -1 };
        let mut error = dx + dy;
        loop {
            if x >= 0 && y >= 0 && (x as usize) < width && (y as usize) < height {
                pixels[y as usize * width + x as usize] = true;
            }
            if x == x1 && y == y1 {
                break;
            }
            let twice = 2 * error;
            if twice >= dy {
                error += dy;
                x += sx;
            }
            if twice <= dx {
                error += dx;
                y += sy;
            }
        }
        pixels
    }

    #[test]
    fn clipped_lines_preserve_bresenham_pixels_in_every_octant_and_mode() {
        for mode in [
            MermaidRenderMode::CellOnly,
            MermaidRenderMode::Braille,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
        ] {
            let mut canvas = Canvas::new(7, 5, mode);
            let (width, height) = canvas.pixel_dimensions();
            let coordinates = [-9, -1, 0, 1, 5, 11, 19];
            for x0 in coordinates {
                for y0 in coordinates {
                    for x1 in coordinates {
                        for y1 in coordinates {
                            canvas.clear();
                            canvas.draw_line(x0, y0, x1, y1);
                            let expected = reference_line((x0, y0), (x1, y1), width, height);
                            for y in 0..height {
                                for x in 0..width {
                                    assert_eq!(
                                        canvas.get_pixel(x, y),
                                        expected[y * width + x],
                                        "{mode:?}: ({x0},{y0})->({x1},{y1}) at ({x},{y})"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn lines_at_integer_limits_are_bounded_and_do_not_overflow() {
        for reverse in [false, true] {
            let (lo, hi) = if reverse {
                (isize::MAX, isize::MIN)
            } else {
                (isize::MIN, isize::MAX)
            };
            let mut canvas = Canvas::new(9, 7, MermaidRenderMode::CellOnly);
            canvas.draw_line(lo, lo, hi, hi);
            for y in 0..7 {
                for x in 0..9 {
                    assert_eq!(canvas.get_pixel(x, y), x == y);
                }
            }
            canvas.clear();
            // x + y = -1 never enters the nonnegative viewport.
            canvas.draw_line(lo, hi, hi, lo);
            assert!((0..7).all(|y| (0..9).all(|x| !canvas.get_pixel(x, y))));

            canvas.clear();
            let (y0, y1) = if reverse { (2, 1) } else { (1, 2) };
            canvas.draw_line(lo, y0, hi, y1);
            for y in 0..7 {
                for x in 0..9 {
                    assert_eq!(canvas.get_pixel(x, y), y == 2);
                }
            }
        }

        let mut visits = 0;
        RasterLine::unsigned(0, 0, usize::MAX, usize::MAX).visit(9, 7, |x, y| {
            assert_eq!(x, y);
            visits += 1;
        });
        assert_eq!(visits, 7);
        for (width, height) in [(0, 0), (0, 7), (9, 0)] {
            let mut canvas = Canvas::new(width, height, MermaidRenderMode::Braille);
            canvas.draw_line(isize::MIN, isize::MIN, isize::MAX, isize::MAX);
            canvas.draw_line(isize::MIN, 0, isize::MAX, 0);
            canvas.draw_line(0, isize::MIN, 0, isize::MAX);
        }
    }

    #[test]
    fn braille_renders_correctly() {
        let mut canvas = Canvas::new(1, 1, MermaidRenderMode::Braille);
        // Set all 8 dots
        canvas.set_pixel(0, 0);
        canvas.set_pixel(0, 1);
        canvas.set_pixel(0, 2);
        canvas.set_pixel(0, 3);
        canvas.set_pixel(1, 0);
        canvas.set_pixel(1, 1);
        canvas.set_pixel(1, 2);
        canvas.set_pixel(1, 3);
        let output = canvas.render();
        assert_eq!(output, "⣿"); // Full braille character
    }

    #[test]
    fn halfblock_renders_correctly() {
        let mut canvas = Canvas::new(1, 1, MermaidRenderMode::HalfBlock);
        canvas.set_pixel(0, 0);
        assert_eq!(canvas.render(), "▀");

        canvas.clear();
        canvas.set_pixel(0, 1);
        assert_eq!(canvas.render(), "▄");

        canvas.set_pixel(0, 0);
        assert_eq!(canvas.render(), "█");
    }

    #[test]
    fn block_renders_all_patterns() {
        let mut canvas = Canvas::new(1, 1, MermaidRenderMode::Block);
        assert_eq!(canvas.render(), " ");

        canvas.set_pixel(0, 0);
        canvas.set_pixel(1, 0);
        assert_eq!(canvas.render(), "▀");

        canvas.set_pixel(0, 1);
        canvas.set_pixel(1, 1);
        assert_eq!(canvas.render(), "█");
    }
}
