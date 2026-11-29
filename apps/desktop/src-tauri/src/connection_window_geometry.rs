#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    fn overlaps(self, other: Self) -> bool {
        let (x, y) = (i64::from(self.x), i64::from(self.y));
        let (ox, oy) = (i64::from(other.x), i64::from(other.y));
        x < ox + i64::from(other.width)
            && ox < x + i64::from(self.width)
            && y < oy + i64::from(other.height)
            && oy < y + i64::from(self.height)
    }
}

pub fn next_grid_cell(
    area: Rect,
    scale: f64,
    rows: u32,
    columns: u32,
    occupied: &[Rect],
) -> Result<Rect, &'static str> {
    if !(1..=6).contains(&rows) || !(1..=6).contains(&columns) || rows * columns > 12 {
        return Err("invalid grid layout");
    }
    if !scale.is_finite() || scale <= 0.0 {
        return Err("monitor scale is unavailable");
    }
    let cell_width = area.width / columns;
    let cell_height = area.height / rows;
    // 600x360 browser content was rendered; reserve 40px for native chrome.
    if f64::from(cell_width) / scale < 600.0 || f64::from(cell_height) / scale < 400.0 {
        return Err("monitor work area is too small for this grid");
    }
    for row in 0..rows {
        for column in 0..columns {
            let x = i64::from(area.x) + i64::from(cell_width) * i64::from(column);
            let y = i64::from(area.y) + i64::from(cell_height) * i64::from(row);
            let cell = Rect {
                x: i32::try_from(x).map_err(|_| "monitor coordinates are invalid")?,
                y: i32::try_from(y).map_err(|_| "monitor coordinates are invalid")?,
                width: cell_width,
                height: cell_height,
            };
            if !occupied.iter().any(|other| cell.overlaps(*other)) {
                return Ok(cell);
            }
        }
    }
    Err("all grid cells are occupied")
}

#[cfg(test)]
mod tests {
    use super::{Rect, next_grid_cell};

    #[test]
    fn allocates_and_reuses_cells_without_overflow() {
        let area = Rect {
            x: -2400,
            y: 100,
            width: 2400,
            height: 1600,
        };
        let first = next_grid_cell(area, 1.0, 2, 3, &[]).unwrap();
        let second = next_grid_cell(area, 1.0, 2, 3, &[first]).unwrap();
        assert_eq!(
            (first.x, first.y, first.width, first.height),
            (-2400, 100, 800, 800)
        );
        assert_eq!(second.x, -1600);
        assert_eq!(next_grid_cell(area, 1.0, 2, 3, &[second]).unwrap(), first);
        let mut all = Vec::new();
        for _ in 0..6 {
            all.push(next_grid_cell(area, 1.0, 2, 3, &all).unwrap());
        }
        assert_eq!(
            next_grid_cell(area, 1.0, 2, 3, &all),
            Err("all grid cells are occupied")
        );
        assert_eq!(next_grid_cell(area, 1.0, 3, 2, &[]).unwrap().height, 533);
        assert!(next_grid_cell(area, 1.0, 0, 2, &[]).is_err());
        assert!(next_grid_cell(area, 2.0, 2, 3, &[]).is_err());
        assert!(next_grid_cell(area, 1.0, 3, 5, &[]).is_err());
    }

    #[test]
    fn rejects_invalid_scale_and_out_of_range_coordinates() {
        let area = Rect {
            x: i32::MAX,
            y: 0,
            width: 2400,
            height: 800,
        };
        assert_eq!(
            next_grid_cell(area, f64::NAN, 1, 2, &[]),
            Err("monitor scale is unavailable")
        );
        let first = next_grid_cell(area, 1.0, 1, 2, &[]).unwrap();
        assert_eq!(
            next_grid_cell(area, 1.0, 1, 2, &[first]),
            Err("monitor coordinates are invalid")
        );
    }
}
