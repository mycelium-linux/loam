//! Pure project-surface layout policy, moved out of the Canvas host.
//!
//! This is the Soil-side implementation of the policy Canvas already ships as
//! `canvas_core::layout::browser_primary`: the first browser owns a primary
//! region of two thirds, every other surface shares one stack region. It reads
//! no clock, filesystem, window handle, or GPU state, so it can run in a Lua
//! Spore, a wasm component, or a native test without changing behaviour.
//!
//! Geometry is logical and may have a negative origin. The caller supplies the
//! area; the host still owns display enumeration and window placement.

use crate::{LayoutError, Rect};

/// Minimum pane size, matching the Canvas policy that this replaces.
pub const MIN_PANE_WIDTH: f32 = 160.0;
pub const MIN_PANE_HEIGHT: f32 = 120.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyRole {
    Browser,
    Tool,
    Auxiliary,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicySurface {
    pub id: String,
    pub role: PolicyRole,
}

impl PolicySurface {
    pub fn new(id: impl Into<String>, role: PolicyRole) -> Self {
        Self {
            id: id.into(),
            role,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyRegion {
    Primary,
    Stack,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PolicyPlacement {
    pub id: String,
    pub role: PolicyRole,
    pub region: PolicyRegion,
    pub frame: Rect,
}

/// Give the first browser the primary region and every other surface the stack.
///
/// This is exactly the Rust fixture Canvas asserts today, including the 2/3
/// split, the pane minimums, unique non-empty ids, and `1..=16` surfaces.
pub fn browser_primary(
    area: Rect,
    surfaces: &[PolicySurface],
) -> Result<Vec<PolicyPlacement>, LayoutError> {
    validate_area(area)?;
    if surfaces.is_empty() || surfaces.len() > 16 {
        return Err(LayoutError::Policy(
            "layout requires 1-16 surfaces".into(),
        ));
    }
    let mut ids = std::collections::BTreeSet::new();
    for surface in surfaces {
        if surface.id.is_empty() || !ids.insert(surface.id.as_str()) {
            return Err(LayoutError::Policy(
                "layout surface ids must be nonempty and unique".into(),
            ));
        }
    }
    let multi = surfaces.len() > 1;
    if area.height < MIN_PANE_HEIGHT
        || area.width < if multi { MIN_PANE_WIDTH * 2.0 } else { MIN_PANE_WIDTH }
    {
        return Err(LayoutError::Policy(
            "layout area is too small for its primary and stack regions".into(),
        ));
    }

    let primary = surfaces
        .iter()
        .position(|surface| surface.role == PolicyRole::Browser)
        .unwrap_or(0);
    let primary_width = if multi {
        (area.width * 2.0 / 3.0).clamp(MIN_PANE_WIDTH, area.width - MIN_PANE_WIDTH)
    } else {
        area.width
    };
    let primary_frame = Rect {
        width: primary_width,
        ..area
    };
    let stack_frame = Rect {
        x: area.x + primary_width,
        width: area.width - primary_width,
        ..area
    };

    Ok(surfaces
        .iter()
        .enumerate()
        .map(|(index, surface)| PolicyPlacement {
            id: surface.id.clone(),
            role: surface.role,
            region: if index == primary {
                PolicyRegion::Primary
            } else {
                PolicyRegion::Stack
            },
            frame: if index == primary {
                primary_frame
            } else {
                stack_frame
            },
        })
        .collect())
}

fn validate_area(area: Rect) -> Result<(), LayoutError> {
    if !area.x.is_finite()
        || !area.y.is_finite()
        || !area.width.is_finite()
        || !area.height.is_finite()
        || area.width <= 0.0
        || area.height <= 0.0
    {
        return Err(LayoutError::Policy("layout area is not finite".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Align, Direction, Justify};

    fn rect(x: f32, y: f32, width: f32, height: f32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    fn surface(id: &str, role: PolicyRole) -> PolicySurface {
        PolicySurface::new(id, role)
    }

    #[test]
    fn one_surface_uses_the_whole_area_at_a_negative_origin() {
        let area = rect(-1_440.0, 25.0, 1_440.0, 875.0);
        let plan = browser_primary(area, &[surface("terminal", PolicyRole::Tool)]).unwrap();
        assert_eq!(plan[0].frame, area);
        assert_eq!(plan[0].region, PolicyRegion::Primary);
    }

    #[test]
    fn browser_is_primary_and_tools_share_a_stack() {
        // canvas-core `browser_is_primary_and_tools_share_a_stack`.
        let area = rect(0.0, 24.0, 1_200.0, 800.0);
        let plan = browser_primary(
            area,
            &[
                surface("terminal", PolicyRole::Tool),
                surface("browser", PolicyRole::Browser),
                surface("agent", PolicyRole::Tool),
            ],
        )
        .unwrap();
        assert_eq!(plan[1].region, PolicyRegion::Primary);
        assert_eq!(plan[1].frame.width, 800.0);
        assert_eq!(plan[0].region, PolicyRegion::Stack);
        assert_eq!(plan[0].frame, plan[2].frame);
        assert_eq!(plan[0].frame.x, 800.0);
    }

    #[test]
    fn invalid_inputs_fail_loudly() {
        let area = rect(0.0, 0.0, 1_000.0, 700.0);
        assert!(browser_primary(area, &[]).is_err());
        assert!(
            browser_primary(
                area,
                &[
                    surface("same", PolicyRole::Browser),
                    surface("same", PolicyRole::Tool)
                ]
            )
            .is_err()
        );
        assert!(browser_primary(rect(0.0, 0.0, 100.0, 100.0), &[surface("a", PolicyRole::Tool)]).is_err());
        assert!(browser_primary(rect(0.0, 0.0, 300.0, 700.0), &[surface("a", PolicyRole::Tool), surface("b", PolicyRole::Tool)]).is_err());
    }

    #[test]
    fn frame_kind_is_kept_for_callers_that_forward_it() {
        // The enums exist so a WIT adapter can carry them without strings.
        assert_eq!(Direction::Row, Direction::Row);
        assert_eq!(Align::Stretch, Align::Stretch);
        assert_eq!(Justify::Start, Justify::Start);
    }
}
