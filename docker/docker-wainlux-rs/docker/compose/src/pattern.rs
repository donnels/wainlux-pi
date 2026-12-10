//! Test patterns for the ladder.

use laser::Raster;

pub fn checkboxes(count: u32, columns: u32, box_px: u32, gap_px: u32, line_px: u32) -> Result<Raster, String> {
    if count == 0 || count > 100 || columns == 0 || columns > count || box_px < 3 || gap_px == 0 || line_px == 0 || line_px * 2 >= box_px {
        return Err("checkbox grid needs 1..=100 boxes, valid columns and positive fitting dimensions".into());
    }
    let rows = count.div_ceil(columns);
    let width = columns.checked_mul(box_px).and_then(|value| value.checked_add((columns - 1).checked_mul(gap_px)?)).ok_or("checkbox grid width overflow")?;
    let height = rows.checked_mul(box_px).and_then(|value| value.checked_add((rows - 1).checked_mul(gap_px)?)).ok_or("checkbox grid height overflow")?;
    if width > 10000 || height > 10000 { return Err("checkbox grid exceeds 10000 pixels".into()); }
    let mut raster = Raster::new(width, height);
    for index in 0..count {
        let x = (index % columns) * (box_px + gap_px);
        let y = (index / columns) * (box_px + gap_px);
        for offset in 0..box_px {
            for thickness in 0..line_px {
                raster.set(x + offset, y + thickness, true);
                raster.set(x + offset, y + box_px - 1 - thickness, true);
                raster.set(x + thickness, y + offset, true);
                raster.set(x + box_px - 1 - thickness, y + offset, true);
            }
        }
    }
    Ok(raster)
}

pub fn vertical_strip(height: u32, side: u32, gap_start: u32, gap_length: u32, continuous: bool) -> Result<Raster, String> {
    let gap_end = gap_start.checked_add(gap_length).ok_or("strip gap overflow")?;
    if height > 10000 || side == 0 || side > 10000 || gap_length == 0
        || gap_start < side || height < side || gap_end > height - side
    {
        return Err("vertical strip markers and gap must fit the height".into());
    }
    let mut raster = Raster::new(side, height);
    for row in 0..height {
        if continuous || row < gap_start || row >= gap_end { raster.set(0, row, true); }
    }
    for start in [0, gap_start - side, gap_end, height - side] {
        raster.fill_rect(0, start, side, side);
    }
    Ok(raster)
}

pub fn registration(side: u32, tail: u32, lead_rows: u32) -> Result<Raster, String> {
    let width = side.checked_add(tail).ok_or("registration width overflow")?;
    let height = side.checked_add(lead_rows).ok_or("registration height overflow")?;
    if side == 0 || tail == 0 || width > 10000 || height > 10000 {
        return Err("registration dimensions must be positive and at most 10000 pixels".into());
    }
    let mut raster = Raster::new(width, height);
    for row in 0..lead_rows { raster.set(0, row, true); }
    for row in lead_rows..height {
        for column in 0..side { raster.set(column, row, true); }
    }
    for column in side..width { raster.set(column, lead_rows + side / 2, true); }
    Ok(raster)
}

pub fn corner_frame(width: u32, height: u32, side: u32, gap: u32) -> Result<Raster, String> {
    let occupied = side.checked_mul(2).and_then(|value| value.checked_add(gap));
    if side == 0 || width > 10000 || height > 10000
        || occupied.map_or(true, |value| value > width || value > height)
    {
        return Err("corner squares and centre gaps must fit inside the rectangle".into());
    }
    let mut raster = Raster::new(width, height);
    let horizontal_gap = (width - gap) / 2;
    let vertical_gap = (height - gap) / 2;
    for column in 0..width {
        if column < horizontal_gap || column >= horizontal_gap + gap {
            raster.set(column, 0, true);
            raster.set(column, height - 1, true);
        }
    }
    for row in 0..height {
        if row < vertical_gap || row >= vertical_gap + gap {
            raster.set(0, row, true);
            raster.set(width - 1, row, true);
        }
    }
    raster.fill_rect(0, 0, side, side);
    raster.fill_rect(width - side, 0, side, side);
    raster.fill_rect(0, height - side, side, side);
    raster.fill_rect(width - side, height - side, side, side);
    Ok(raster)
}

pub fn limit_squares(side: u32, gap: u32, drop: u32) -> Result<Raster, String> {
    let width = side.checked_mul(7).and_then(|value| gap.checked_mul(6).and_then(|space| value.checked_add(space)));
    let height = drop.checked_mul(6).and_then(|value| value.checked_add(side));
    let (width, height) = match (width, height) {
        (Some(width), Some(height)) if side > 0 && drop > 0 && width <= 10000 && height <= 10000 => (width, height),
        _ => return Err("seven-square dimensions must be positive and fit within 10000 pixels".into()),
    };
    let mut raster = Raster::new(width, height);
    for index in 0..7 {
        raster.fill_rect(index * (side + gap), index * drop, side, side);
    }
    Ok(raster)
}

pub fn limit_stairs(width: u32, rows: u32) -> Result<Raster, String> {
    if rows == 0 || width < rows || width > 10000 || rows > 10000 {
        return Err("stairs need 1..=width rows and dimensions at most 10000 pixels".into());
    }
    let length = width / rows;
    let mut raster = Raster::new(width, rows);
    for row in 0..rows {
        raster.set(0, row, true);
        for column in row * length..(row + 1) * length {
            raster.set(column, row, true);
        }
    }
    Ok(raster)
}

pub fn located_limit_stairs(width: u32, rows: u32, locator_side: u32, gap: u32) -> Result<Raster, String> {
    let stairs = limit_stairs(width, rows)?;
    let prefix = locator_side.checked_add(gap).ok_or("locator dimensions overflow")?;
    let height = prefix.checked_add(rows).ok_or("pattern height overflow")?;
    if locator_side == 0 || locator_side > width || height > 10000 {
        return Err("locator must fit the pattern width and total height must not exceed 10000 pixels".into());
    }
    let mut raster = Raster::new(width, height);
    for row in 0..prefix {
        raster.set(0, row, true);
        if row < locator_side {
            for column in 0..locator_side {
                raster.set(column, row, true);
            }
        }
    }
    for row in 0..rows {
        for column in 0..width {
            raster.set(column, prefix + row, stairs.get(column, row));
        }
    }
    Ok(raster)
}

/// Two `side` squares on a diagonal, the second `gap` right of and below the first's corner.
/// The `gap` rows between them carry no burn data.
pub fn blank_rows(side: u32, gap: u32) -> Raster {
    let n = 2 * side + gap;
    let mut r = Raster::new(n, n);
    r.fill_rect(0, 0, side, side);
    r.fill_rect(side + gap, side + gap, side, side);
    r
}

/// Continuous single-pixel rectangular perimeter. Every row has ink (one K6 band).
pub fn outline_box(width: u32, height: u32) -> Result<Raster, String> {
    if width < 2 || height < 2 || width > 10000 || height > 10000 {
        return Err("outline box dimensions must be 2..=10000 pixels".into());
    }
    let mut r = Raster::new(width, height);
    for col in 0..width {
        r.set(col, 0, true);
        r.set(col, height - 1, true);
    }
    for row in 0..height {
        r.set(0, row, true);
        r.set(width - 1, row, true);
    }
    Ok(r)
}

fn render_tight_label(label: &str, px_per_mm: f32) -> Result<Raster, String> {
    let font_px = (2.4 * px_per_mm).max(8.0);
    let box_w = ((label.len() as f32) * font_px * 0.8 + 8.0).ceil() as u32;
    let box_h = (font_px * 1.4 + 6.0).ceil() as u32;
    let raw = crate::text::raster_with_font(label, "mono", font_px, box_w.max(12), box_h.max(12))?;
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (raw.width, raw.height, 0u32, 0u32);
    for row in 0..raw.height {
        for col in 0..raw.width {
            if raw.get(col, row) {
                min_x = min_x.min(col);
                min_y = min_y.min(row);
                max_x = max_x.max(col);
                max_y = max_y.max(row);
            }
        }
    }
    let (cw, ch) = (max_x - min_x + 1, max_y - min_y + 1);
    let mut cropped = Raster::new(cw, ch);
    for row in 0..ch {
        for col in 0..cw {
            if raw.get(min_x + col, min_y + row) {
                cropped.set(col, row, true);
            }
        }
    }
    Ok(cropped)
}

fn stamp(dst: &mut Raster, src: &Raster, ox: u32, oy: u32) {
    for row in 0..src.height {
        let dy = oy + row;
        if dy >= dst.height { break; }
        for col in 0..src.width {
            let dx = ox + col;
            if dx < dst.width && src.get(col, row) {
                dst.set(dx, dy, true);
            }
        }
    }
}

/// Vertical caliper ruler on left and right edges (1 mm ticks, 1-px lines, continuous spines).
pub fn caliper_vertical(width: u32, height: u32, px_per_mm: f32) -> Result<Raster, String> {
    if width < 10 || height < 10 || width > 10000 || height > 10000 || !px_per_mm.is_finite() || px_per_mm <= 0.0 {
        return Err("caliper ruler needs valid positive dimensions and pixel scale".into());
    }
    let mut r = Raster::new(width, height);
    for row in 0..height {
        r.set(0, row, true);
        r.set(width - 1, row, true);
    }
    let max_mm = (height as f32 / px_per_mm).floor() as u32;
    let gap_px = (0.8 * px_per_mm).round().max(2.0) as u32;
    for mm in 0..=max_mm {
        let row = ((mm as f32) * px_per_mm).round() as u32;
        let row = row.min(height - 1);
        let tick_mm = if mm % 10 == 0 { 6.0 } else if mm % 5 == 0 || mm == max_mm { 4.0 } else { 2.0 };
        let tick_px = ((tick_mm * px_per_mm).round() as u32).clamp(1, width / 2);
        for offset in 0..tick_px {
            r.set(offset, row, true);
            r.set(width - 1 - offset, row, true);
        }
        let show_label = mm % 10 == 0 || (mm == max_mm && max_mm % 10 >= 4);
        if show_label {
            let label = render_tight_label(&mm.to_string(), px_per_mm)?;
            if tick_px + gap_px + label.width < width / 2 && label.height <= height {
                let y = if mm == 0 {
                    gap_px.min(height - label.height)
                } else if mm == max_mm {
                    height.saturating_sub(label.height + gap_px)
                } else {
                    row.saturating_sub(label.height / 2).min(height - label.height)
                };
                stamp(&mut r, &label, tick_px + gap_px, y);
                stamp(&mut r, &label, width - tick_px - gap_px - label.width, y);
            }
        }
    }
    Ok(r)
}

/// Horizontal caliper ruler on top and bottom edges (1 mm ticks, 1-px lines, continuous side bridges).
pub fn caliper_horizontal(width: u32, height: u32, px_per_mm: f32) -> Result<Raster, String> {
    if width < 10 || height < 10 || width > 10000 || height > 10000 || !px_per_mm.is_finite() || px_per_mm <= 0.0 {
        return Err("caliper ruler needs valid positive dimensions and pixel scale".into());
    }
    let mut r = outline_box(width, height)?;
    let max_mm = (width as f32 / px_per_mm).floor() as u32;
    let gap_px = (0.8 * px_per_mm).round().max(2.0) as u32;
    for mm in 0..=max_mm {
        let col = ((mm as f32) * px_per_mm).round() as u32;
        let col = col.min(width - 1);
        let tick_mm = if mm % 10 == 0 { 6.0 } else if mm % 5 == 0 || mm == max_mm { 4.0 } else { 2.0 };
        let tick_px = ((tick_mm * px_per_mm).round() as u32).clamp(1, height / 2);
        for offset in 0..tick_px {
            r.set(col, offset, true);
            r.set(col, height - 1 - offset, true);
        }
        let show_label = mm % 10 == 0 || (mm == max_mm && max_mm % 10 >= 4);
        if show_label {
            let label = render_tight_label(&mm.to_string(), px_per_mm)?;
            if tick_px + gap_px + label.height < height / 2 && label.width + 2 * gap_px <= width {
                let x = col.saturating_sub(label.width / 2).clamp(gap_px, width - label.width - gap_px);
                stamp(&mut r, &label, x, tick_px + gap_px);
                stamp(&mut r, &label, x, height - tick_px - gap_px - label.height);
            }
        }
    }
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sixteen_checkbox_grid_has_sixteen_blank_outlines() {
        let raster = checkboxes(16, 2, 70, 16, 7).unwrap();
        assert_eq!((raster.width, raster.height), (156, 672));
        for index in 0..16 {
            let x=(index%2)*86; let y=(index/2)*86;
            assert!(raster.get(x,y));
            assert!(raster.get(x+69,y+69));
            assert!(!raster.get(x+35,y+35), "box interior stays blank for a pen mark");
        }
        assert!(checkboxes(16,0,70,16,7).is_err());
    }

    #[test]
    fn vertical_comparison_changes_only_the_intended_rows() {
        let a = vertical_strip(1549, 40, 574, 400, false).unwrap();
        let b = vertical_strip(1549, 40, 574, 400, true).unwrap();
        let c = vertical_strip(1500, 40, 574, 400, false).unwrap();
        let mut differences = 0;
        for row in 0..1549 {
            for column in 0..40 {
                if a.get(column, row) != b.get(column, row) {
                    assert_eq!(column, 0);
                    assert!((574..974).contains(&row));
                    differences += 1;
                }
            }
        }
        assert_eq!(differences, 400);
        for row in 0..1460 {
            for column in 0..40 { assert_eq!(a.get(column, row), c.get(column, row)); }
        }
        for start in [0, 534, 974, 1460] {
            assert!(c.get(39, start) && c.get(39, start + 39));
        }
        assert!(vertical_strip(500, 40, 574, 400, false).is_err());
    }

    #[test]
    fn registration_changes_only_the_leading_line() {
        let short = registration(40, 60, 0).unwrap();
        let long = registration(40, 60, 400).unwrap();
        for row in 0..400 {
            for column in 0..100 { assert_eq!(long.get(column, row), column == 0); }
        }
        for row in 0..40 {
            for column in 0..100 { assert_eq!(short.get(column, row), long.get(column, row + 400)); }
        }
        assert!(short.get(99, 20));
        assert!(!short.get(99, 19));
    }

    #[test]
    fn continuous_frame_has_ink_in_every_row() {
        let raster = corner_frame(1600, 1549, 40, 0).unwrap();
        for row in 0..1549 {
            assert!(raster.get(0, row) && raster.get(1599, row));
        }
    }

    #[test]
    fn corner_frame_has_four_squares_and_exact_centre_gaps() {
        let raster = corner_frame(1600, 1549, 40, 400).unwrap();
        for row in 0..1549 {
            for column in 0..1600 {
                let corner = (column < 40 || column >= 1560) && (row < 40 || row >= 1509);
                let horizontal = (row == 0 || row == 1548) && (column < 600 || column >= 1000);
                let vertical = (column == 0 || column == 1599) && (row < 574 || row >= 974);
                assert_eq!(raster.get(column, row), corner || horizontal || vertical, "at {column},{row}");
            }
        }
        assert!(corner_frame(100, 100, 40, 40).is_err());
    }

    #[test]
    fn seven_squares_have_exact_edges_and_no_locator() {
        let raster = limit_squares(40, 20, 2).unwrap();
        assert_eq!((raster.width, raster.height), (400, 52));
        assert_eq!(raster.bits.iter().filter(|pixel| **pixel).count(), 7 * 40 * 40);
        for index in 0..7 {
            let left = index * 60;
            let top = index * 2;
            assert!(raster.get(left, top));
            assert!(raster.get(left + 39, top + 39));
            if top > 0 { assert!(!raster.get(left, top - 1)); }
            if top + 40 < raster.height { assert!(!raster.get(left, top + 40)); }
        }
        assert!(limit_squares(0, 20, 2).is_err());
    }

    #[test]
    fn locator_and_stairs_share_one_raster_and_reference() {
        let raster = located_limit_stairs(400, 20, 40, 40).unwrap();
        assert_eq!((raster.width, raster.height), (400, 100));
        for row in 0..100 {
            assert!(raster.get(0, row));
        }
        assert!(raster.get(39, 39));
        assert!(!raster.get(40, 39));
        assert!(!raster.get(1, 40));
        assert!(raster.get(19, 80));
        assert!(!raster.get(20, 80));
        assert!(raster.get(399, 99));
        assert!(located_limit_stairs(20, 20, 40, 40).is_err());
    }

    #[test]
    fn stairs_have_one_row_steps_and_a_zero_line() {
        let raster = limit_stairs(1600, 120).unwrap();
        for row in 0..120 {
            for column in 0..1600 {
                assert_eq!(raster.get(column, row), column == 0 || (row * 13..(row + 1) * 13).contains(&column));
            }
        }
        assert!(limit_stairs(100, 0).is_err());
        assert!(limit_stairs(100, 101).is_err());
    }

    #[test]
    fn gap_rows_are_empty_and_squares_full() {
        let r = blank_rows(100, 100);
        assert_eq!((r.width, r.height), (300, 300));
        assert!(r.get(0, 0) && r.get(99, 99) && r.get(200, 200) && r.get(299, 299));
        for y in 100..200 {
            assert!((0..300).all(|x| !r.get(x, y)), "row {y} must be blank");
        }
    }

    #[test]
    fn gap_holds_whole_all_zero_k6_chunks() {
        // 300 px rows pack to 38 bytes. Blank rows 100..200 = bytes 3800..7600.
        let r = blank_rows(100, 100);
        let row_bytes = (r.width as usize + 7) / 8;
        let (start, end) = (100 * row_bytes, 200 * row_bytes);
        let whole = (0..end).step_by(1900).filter(|c| *c >= start && c + 1900 <= end).count();
        assert_eq!(whole, 2, "chunks 3800..5700 and 5700..7600 carry only zeros");
    }

    #[test]
    fn caliper_rulers_and_outline_box_have_ink_in_every_row() {
        let v = caliper_vertical(1600, 1500, 20.0).unwrap();
        assert_eq!((v.width, v.height), (1600, 1500));
        for row in 0..v.height {
            assert!(v.get(0, row) && v.get(1599, row), "vertical spines missing at row {row}");
        }
        // 10 mm tick = 6 mm = 120 px; 5 mm tick = 4 mm = 80 px; 1 mm tick = 2 mm = 40 px
        assert!(v.get(119, 200) && !v.get(120, 200));
        assert!(v.get(79, 100) && !v.get(80, 100));
        assert!(v.get(39, 20) && !v.get(40, 20));
        // Label "10" stamped right of 10 mm tick
        assert!((130..220).any(|c| (175..225).any(|r| v.get(c, r))));

        let h = caliper_horizontal(1600, 1500, 20.0).unwrap();
        for row in 0..h.height {
            assert!(h.get(0, row) && h.get(1599, row), "horizontal side bridges missing at row {row}");
        }
        assert!(h.get(200, 119) && !h.get(200, 120));
        assert!(h.get(100, 79) && !h.get(100, 80));
        assert!(h.get(20, 39) && !h.get(20, 40));

        let b = outline_box(400, 300).unwrap();
        for row in 0..b.height {
            assert!(b.get(0, row) && b.get(399, row));
        }
        assert!(!b.get(1, 1) && !b.get(398, 298));
    }
}
