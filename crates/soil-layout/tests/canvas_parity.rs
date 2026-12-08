//! Parity between Soil's pure layout solver and Canvas's native layout policy.
//!
//! The fixtures are the rectangles Canvas already asserts in
//! `canvas-core/src/layout.rs` (`browser_is_primary_and_tools_share_a_stack`,
//! `one_surface_uses_the_whole_area`) and `canvas/src/compose.rs`
//! (`tiling_four_surfaces_makes_a_two_by_two_grid`). They are expressed here as
//! the equivalent Soil layout tree, so a future move of the policy into Soil can
//! be checked against the Rust implementation that ships today.
//!
//! Canvas frames are area-relative in these fixtures; the solver root starts at
//! (0,0), so the origins line up without subtracting a display offset.

use soil_layout::{
    LayoutResult, LayoutStyle, Node, Rect, Size, TextMeasurer, TextStyle, solve,
};

struct NoText;

impl TextMeasurer for NoText {
    fn measure(&mut self, _text: &str, _style: &TextStyle, _max_width: Option<f32>) -> Size {
        Size::ZERO
    }
}

fn solve_tree(root: Node, width: f32, height: f32) -> LayoutResult {
    solve(&root, Size::new(width, height), &mut NoText).expect("soil layout")
}

fn frame(result: &LayoutResult, id: &str) -> Rect {
    result
        .nodes
        .iter()
        .find(|node| node.id == id)
        .unwrap_or_else(|| panic!("no node {id}"))
        .rect
}

fn cell(id: &str) -> Node {
    Node::container(
        id,
        LayoutStyle {
            flex_grow: 1.0,
            ..LayoutStyle::default()
        },
        Vec::new(),
    )
}

#[test]
fn canvas_browser_primary_matches_the_rust_fixture() {
    // canvas-core `browser_is_primary_and_tools_share_a_stack`:
    // area 1200x800, browser primary 800 wide, stack at x=800 width 400.
    let root = Node::container(
        "root",
        LayoutStyle::row(),
        vec![
            Node::container(
                "browser",
                LayoutStyle {
                    width: Some(800.0),
                    ..LayoutStyle::default()
                },
                Vec::new(),
            ),
            Node::container(
                "stack",
                LayoutStyle {
                    flex_grow: 1.0,
                    ..LayoutStyle::default()
                },
                Vec::new(),
            ),
        ],
    );
    let result = solve_tree(root, 1_200.0, 800.0);
    assert_eq!(
        frame(&result, "browser"),
        Rect {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 800.0
        }
    );
    assert_eq!(
        frame(&result, "stack"),
        Rect {
            x: 800.0,
            y: 0.0,
            width: 400.0,
            height: 800.0
        }
    );
}

#[test]
fn canvas_single_surface_fills_the_area() {
    // canvas-core `one_surface_uses_the_whole_area`: 1440x875.
    let root = Node::container("root", LayoutStyle::row(), vec![cell("terminal")]);
    let result = solve_tree(root, 1_440.0, 875.0);
    assert_eq!(
        frame(&result, "terminal"),
        Rect {
            x: 0.0,
            y: 0.0,
            width: 1_440.0,
            height: 875.0
        }
    );
}

#[test]
fn canvas_tile_grid_matches_the_rust_fixture() {
    // canvas `tiling_four_surfaces_makes_a_two_by_two_grid`: 1200x800 gives
    // 600x400 quadrants.
    let row = |top: &str, bottom: &str| {
        Node::container(
            top,
            LayoutStyle {
                flex_grow: 1.0,
                ..LayoutStyle::row()
            },
            vec![cell(bottom), cell(&format!("{bottom}-right"))],
        )
    };
    let root = Node::container(
        "root",
        LayoutStyle {
            direction: soil_layout::Direction::Column,
            ..LayoutStyle::default()
        },
        vec![row("row-0", "r0c0"), row("row-1", "r1c0")],
    );
    let result = solve_tree(root, 1_200.0, 800.0);
    for (id, x, y) in [
        ("r0c0", 0.0, 0.0),
        ("r0c0-right", 600.0, 0.0),
        ("r1c0", 0.0, 400.0),
        ("r1c0-right", 600.0, 400.0),
    ] {
        assert_eq!(
            frame(&result, id),
            Rect {
                x,
                y,
                width: 600.0,
                height: 400.0
            },
            "{id} cell"
        );
    }
}

#[test]
fn soil_policy_browser_primary_matches_canvas_rectangles() {
    use soil_layout::policy::{
        PolicyRegion, PolicyRole, PolicySurface, browser_primary as soil_browser_primary,
    };

    // The direct policy function, not just the equivalent Taffy tree, must
    // reproduce canvas-core's `browser_is_primary_and_tools_share_a_stack`.
    let plan = soil_browser_primary(
        Rect {
            x: 0.0,
            y: 24.0,
            width: 1_200.0,
            height: 800.0,
        },
        &[
            PolicySurface::new("terminal", PolicyRole::Tool),
            PolicySurface::new("browser", PolicyRole::Browser),
            PolicySurface::new("agent", PolicyRole::Tool),
        ],
    )
    .unwrap();
    assert_eq!(plan[1].region, PolicyRegion::Primary);
    assert_eq!(
        plan[1].frame,
        Rect {
            x: 0.0,
            y: 24.0,
            width: 800.0,
            height: 800.0
        }
    );
    assert_eq!(plan[0].region, PolicyRegion::Stack);
    assert_eq!(plan[0].frame, plan[2].frame);
    assert_eq!(
        plan[0].frame,
        Rect {
            x: 800.0,
            y: 24.0,
            width: 400.0,
            height: 800.0
        }
    );

    // canvas-core `one_surface_uses_the_whole_area`, including negative origin.
    let area = Rect {
        x: -1_440.0,
        y: 25.0,
        width: 1_440.0,
        height: 875.0,
    };
    let plan =
        soil_browser_primary(area, &[PolicySurface::new("terminal", PolicyRole::Tool)]).unwrap();
    assert_eq!(plan[0].frame, area);
    assert_eq!(plan[0].region, PolicyRegion::Primary);
}
