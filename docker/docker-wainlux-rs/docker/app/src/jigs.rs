//! Jig definitions: one declarative TOML file per jig (ADR-037).
//! Each jig declares a safe `burn_area` keep-in rectangle inside machine reach,
//! optional pocket dimensions (shape fit, never material lock-in), and piece placement.

use compose::place::Placement;
use laser::{Info, Rect};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;

fn default_true() -> bool {
    true
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BurnArea {
    pub x_mm: f32,
    pub y_mm: f32,
    pub width_mm: f32,
    pub height_mm: f32,
}

impl BurnArea {
    pub fn rect(self) -> Rect {
        Rect { x: self.x_mm, y: self.y_mm, w: self.width_mm, h: self.height_mm }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Jig {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub mount: String,
    #[serde(default)]
    pub mount_revision: String,
    #[serde(default)]
    pub note: String,
    /// Hard keep-in zone in bed coordinates (mm from top-left home).
    pub burn_area: BurnArea,
    /// Optional pocket size [width_mm, height_mm]. Omitted = open jig (any shape and material).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pocket_mm: Option<(f32, f32)>,
    /// Optional explicit piece top-left [x_mm, y_mm] relative to `burn_area` top-left.
    /// When omitted, the piece starts centred inside `burn_area`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub piece_origin_mm: Option<(f32, f32)>,
    /// Fine [dx_mm, dy_mm] offset applied on top of `piece_origin_mm` (or centred default).
    #[serde(default)]
    pub piece_offset_mm: (f32, f32),
    /// Default etch-area centering rule (true = symmetric on piece, false = free inside piece ∩ burn_area).
    #[serde(default = "default_true")]
    pub symmetric: bool,
}

impl Jig {
    pub fn placement(&self, info: &Info, piece_size_mm: (f32, f32), symmetric_override: Option<bool>) -> Result<Placement, String> {
        let (pw, ph) = piece_size_mm;
        if let Some((pocket_w, pocket_h)) = self.pocket_mm {
            if pw > pocket_w + 0.01 || ph > pocket_h + 0.01 {
                return Err(format!(
                    "piece {:.2}x{:.2} mm does not fit jig '{}' pocket {:.2}x{:.2} mm",
                    pw, ph, self.id, pocket_w, pocket_h
                ));
            }
        }
        let area = self.burn_area.rect();
        let (base_x, base_y) = match self.piece_origin_mm {
            Some((ox, oy)) => (area.x + ox, area.y + oy),
            None => (area.x + (area.w - pw) / 2.0, area.y + (area.h - ph) / 2.0),
        };
        let piece = Rect {
            x: base_x + self.piece_offset_mm.0,
            y: base_y + self.piece_offset_mm.1,
            w: pw,
            h: ph,
        };
        Placement::in_burn_area(info.reach_mm, area, piece, symmetric_override.unwrap_or(self.symmetric))
    }
}

pub fn parse(text: &str, info: &Info) -> Result<Jig, String> {
    let jig: Jig = toml::from_str(text).map_err(|e| e.to_string())?;
    if jig.id.trim().is_empty()
        || !jig.id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("jig id must be non-empty ASCII alphanumeric, '-' or '_'".into());
    }
    if jig.name.trim().is_empty() {
        return Err(format!("jig '{}': name is required", jig.id));
    }
    if let Some((pw, ph)) = jig.pocket_mm {
        if !pw.is_finite() || !ph.is_finite() || pw <= 0.0 || ph <= 0.0 {
            return Err(format!("jig '{}': pocket_mm must be finite and positive", jig.id));
        }
    }
    if let Some((ox, oy)) = jig.piece_origin_mm {
        if !ox.is_finite() || !oy.is_finite() {
            return Err(format!("jig '{}': piece_origin_mm must be finite", jig.id));
        }
    }
    if !jig.piece_offset_mm.0.is_finite() || !jig.piece_offset_mm.1.is_finite() {
        return Err(format!("jig '{}': piece_offset_mm must be finite", jig.id));
    }
    // Validate burn_area fits inside machine reach using a unit probe piece.
    let area = jig.burn_area.rect();
    Placement::in_burn_area(info.reach_mm, area, Rect { x: area.x, y: area.y, w: 1.0, h: 1.0 }, jig.symmetric)
        .map_err(|e| format!("jig '{}': {e}", jig.id))?;
    Ok(jig)
}

pub fn load(directory: &str, info: &Info) -> Result<Vec<Jig>, String> {
    let dir = Path::new(directory);
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut paths = std::fs::read_dir(dir)
        .map_err(|e| format!("jigs {directory}: {e}"))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    paths.sort();
    let mut out = Vec::new();
    let mut ids = BTreeSet::new();
    for path in paths.into_iter().filter(|p| p.extension().and_then(|v| v.to_str()) == Some("toml")) {
        let source = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let jig = parse(&source, info).map_err(|e| format!("{}: {e}", path.display()))?;
        if !ids.insert(jig.id.clone()) {
            return Err(format!("duplicate jig id '{}'", jig.id));
        }
        out.push(jig);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_j_a1_loads_and_places_nfc_card_three_mm_down() {
        let info = k6::info();
        let jigs = load(concat!(env!("CARGO_MANIFEST_DIR"), "/../jigs"), &info).unwrap();
        let ja1 = jigs.iter().find(|j| j.id == "J-A1").expect("J-A1 shipped");
        let place = ja1.placement(&info, (85.45, 53.72), None).unwrap();
        assert!((place.piece.x - (-2.725)).abs() < 0.01);
        assert!((place.piece.y - 13.64).abs() < 0.01);
        assert!(place.symmetric);
        // Oversized piece is rejected by pocket_mm
        assert!(ja1.placement(&info, (90.0, 53.72), None).is_err());
    }

    #[test]
    fn open_jig_accepts_any_piece_size_and_enforces_burn_area() {
        let info = k6::info();
        let toml = r#"
id = "OPEN-DESK"
name = "Open sighting frame"
burn_area = { x_mm = 10.0, y_mm = 10.0, width_mm = 60.0, height_mm = 55.0 }
"#;
        let jig = parse(toml, &info).unwrap();
        let place = jig.placement(&info, (200.0, 120.0), Some(false)).unwrap();
        let etch = place.etch_area().unwrap();
        assert!((etch.x - 10.0).abs() < 0.01 && (etch.w - 60.0).abs() < 0.01);
        assert!((etch.y - 10.0).abs() < 0.01 && (etch.h - 55.0).abs() < 0.01);
    }

    #[test]
    fn burn_area_outside_reach_is_rejected() {
        let info = k6::info();
        let bad = r#"
id = "BAD-1"
name = "Too wide"
burn_area = { x_mm = 0.0, y_mm = 0.0, width_mm = 85.0, height_mm = 75.0 }
"#;
        assert!(parse(bad, &info).is_err());
    }
}
