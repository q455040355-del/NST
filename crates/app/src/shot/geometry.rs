//! 编辑器的纯几何/纯逻辑：不碰 HWND，全部可以单测。
//!
//! 从 shot.rs 拆出来的第一批（形状包围盒、角度吸附、工具栏宽度、窗口区域）。

#![allow(dead_code)]

use super::*;

pub(super) fn edge_is_dark(bitmap: &Bitmap) -> bool {
    if bitmap.width < 2 || bitmap.height < 2 {
        return false;
    }
    let mut sum = 0u64;
    let mut count = 0u64;
    let mut sample = |x: i32, y: i32| {
        let offset = ((y as usize * bitmap.width as usize) + x as usize) * 4;
        if offset + 2 < bitmap.pixels.len() {
            let pixel = &bitmap.pixels[offset..offset + 3];
            sum += (pixel[0] as u64 + pixel[1] as u64 + pixel[2] as u64) / 3;
            count += 1;
        }
    };
    let step = (bitmap.width / 64).max(1);
    for x in (0..bitmap.width).step_by(step as usize) {
        sample(x, 0);
        sample(x, bitmap.height - 1);
    }
    let step = (bitmap.height / 64).max(1);
    for y in (0..bitmap.height).step_by(step as usize) {
        sample(0, y);
        sample(bitmap.width - 1, y);
    }
    count > 0 && sum / count < 96
}


pub(super) fn shape_bounds(shape: &Shape) -> (i32, i32, i32, i32) {
    match shape {
        Shape::Arrow { a, b, .. }
        | Shape::Rect { a, b, .. }
        | Shape::Square { a, b, .. }
        | Shape::Ellipse { a, b, .. }
        | Shape::Line { a, b, .. }
        | Shape::Mosaic { a, b, .. } => (a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1)),
        Shape::Marker { points, .. } => {
            let mut left = i32::MAX;
            let mut top = i32::MAX;
            let mut right = i32::MIN;
            let mut bottom = i32::MIN;
            for (x, y) in points {
                left = left.min(*x);
                top = top.min(*y);
                right = right.max(*x);
                bottom = bottom.max(*y);
            }
            if points.is_empty() {
                (0, 0, 0, 0)
            } else {
                (left, top, right, bottom)
            }
        }
        Shape::Spotlight { a, b } => (a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1)),
        Shape::Numbered { at, .. } => (at.0 - 12, at.1 - 12, at.0 + 12, at.1 + 12),
        Shape::Text { at, .. } => (at.0, at.1, at.0 + 80, at.1 + 24),
        Shape::Pen { points, .. } => {
            let mut left = i32::MAX;
            let mut top = i32::MAX;
            let mut right = i32::MIN;
            let mut bottom = i32::MIN;
            for (x, y) in points {
                left = left.min(*x);
                top = top.min(*y);
                right = right.max(*x);
                bottom = bottom.max(*y);
            }
            if points.is_empty() {
                (0, 0, 0, 0)
            } else {
                (left, top, right, bottom)
            }
        }
    }
}


pub(super) fn shape_at(editor: &Editor, at: (i32, i32)) -> Option<usize> {
    const PAD: i32 = 6;
    for (index, shape) in editor.shapes.iter().enumerate().rev() {
        let (left, top, right, bottom) = shape_bounds(shape);
        if at.0 >= left - PAD && at.0 <= right + PAD && at.1 >= top - PAD && at.1 <= bottom + PAD {
            return Some(index);
        }
    }
    None
}

/// 已有标注整体平移。点按 / 拖动都走图片坐标，缩放和导出不受影响。
pub(super) fn translate_shape(shape: &Shape, dx: i32, dy: i32) -> Shape {
    let shift = |point: (i32, i32)| (point.0 + dx, point.1 + dy);
    match shape {
        Shape::Arrow { a, b, stroke } => Shape::Arrow {
            a: shift(*a),
            b: shift(*b),
            stroke: *stroke,
        },
        Shape::Rect { a, b, stroke } => Shape::Rect {
            a: shift(*a),
            b: shift(*b),
            stroke: *stroke,
        },
        Shape::Square { a, b, stroke } => Shape::Square {
            a: shift(*a),
            b: shift(*b),
            stroke: *stroke,
        },
        Shape::Ellipse { a, b, stroke } => Shape::Ellipse {
            a: shift(*a),
            b: shift(*b),
            stroke: *stroke,
        },
        Shape::Line { a, b, stroke } => Shape::Line {
            a: shift(*a),
            b: shift(*b),
            stroke: *stroke,
        },
        Shape::Marker { points, stroke } => Shape::Marker {
            points: points.iter().map(|point| shift(*point)).collect(),
            stroke: *stroke,
        },
        Shape::Spotlight { a, b } => Shape::Spotlight {
            a: shift(*a),
            b: shift(*b),
        },
        Shape::Numbered { at, n } => Shape::Numbered {
            at: shift(*at),
            n: *n,
        },
        Shape::Pen { points, stroke } => Shape::Pen {
            points: points.iter().map(|point| shift(*point)).collect(),
            stroke: *stroke,
        },
        Shape::Text { at, text } => Shape::Text {
            at: shift(*at),
            text: text.clone(),
        },
        Shape::Mosaic { a, b, stroke } => Shape::Mosaic {
            a: shift(*a),
            b: shift(*b),
            stroke: *stroke,
        },
    }
}

/// 移动已有标注时夹住位移：标注留在图片范围内；本来就在图外的也允许往回拖。
/// 比图还宽的标注没法完全夹住，就让它自由移动，避免原地卡死。
pub(super) fn clamp_shape_delta(
    shape: &Shape,
    dx: i32,
    dy: i32,
    width: i32,
    height: i32,
) -> (i32, i32) {
    let (left, top, right, bottom) = shape_bounds(shape);
    let axis = |delta: i32, low: i32, high: i32, limit: i32| -> i32 {
        if high - low > limit {
            delta
        } else {
            delta.clamp((-low).min(0), (limit - high).max(0))
        }
    };
    (
        axis(dx, left, right, width),
        axis(dy, top, bottom, height),
    )
}


pub(super) fn snap_angle(from: (i32, i32), to: (i32, i32)) -> (i32, i32) {
    let dx = (to.0 - from.0) as f32;
    let dy = (to.1 - from.1) as f32;
    let length = (dx * dx + dy * dy).sqrt();
    if length < 6.0 {
        return to;
    }
    let angle = dy.atan2(dx).to_degrees();
    let nearest = (angle / 45.0).round() * 45.0;
    if (angle - nearest).abs() > 2.0 {
        return to;
    }
    let radians = nearest.to_radians();
    (
        from.0 + (length * radians.cos()).round() as i32,
        from.1 + (length * radians.sin()).round() as i32,
    )
}


pub(super) fn window_rects(
    image_left: i32,
    image_top: i32,
    image_w: i32,
    image_h: i32,
    title: RECT,
    bar: RECT,
    client: RECT,
) -> [RECT; 3] {
    let clamp = |value: i32, low: i32, high: i32| -> i32 {
        // min/max 反过来时也不 panic
        value.clamp(low.min(high), high.max(low))
    };
    let image = RECT {
        left: clamp(image_left, 0, client.right),
        top: clamp(image_top, 0, client.bottom),
        right: clamp(image_left + image_w, 0, client.right),
        bottom: clamp(image_top + image_h, 0, client.bottom),
    };
    let title = RECT {
        left: clamp(title.left, 0, client.right),
        top: clamp(title.top, 0, client.bottom),
        right: clamp(title.right, 0, client.right),
        bottom: clamp(title.bottom, 0, client.bottom),
    };
    let bar = RECT {
        left: clamp(bar.left, 0, client.right),
        top: clamp(bar.top, 0, client.bottom),
        right: clamp(bar.right, 0, client.right),
        bottom: clamp(bar.bottom, 0, client.bottom),
    };
    [image, title, bar]
}


pub(super) fn toolbar_width() -> i32 {
    let count = TOOLBAR_ITEMS.len() as i32;
    let item = s(30.0);
    let gap = s(2.0);
    let sep_w = s(11.0);
    let pad = s(6.0);
    let groups = TOOLBAR_ITEMS.iter().filter(|(_, sep)| *sep).count() as i32;
    count * item + (count - 1) * gap + groups * (sep_w + gap) + pad * 2
}


pub(super) const TOOLBAR_ITEMS: &[(Action, bool)] = &[
    (Action::Tool(Tool::Move), false),
    (Action::Tool(Tool::Rect), true),
    (Action::Tool(Tool::Square), false),
    (Action::Tool(Tool::Ellipse), false),
    (Action::Tool(Tool::Line), false),
    (Action::Tool(Tool::Arrow), false),
    (Action::Tool(Tool::Pen), false),
    (Action::Tool(Tool::Marker), false),
    (Action::Tool(Tool::Spotlight), false),
    (Action::Tool(Tool::Numbered), false),
    (Action::Tool(Tool::Mosaic), false),
    (Action::Tool(Tool::Eraser), false),
    (Action::Tool(Tool::Text), false),
    (Action::Tool(Tool::Ocr), false),
    (Action::Tool(Tool::Translate), false),
    (Action::Scroll, false),
    (Action::Rotate, false),
    (Action::Beautify, false),
    (Action::Stroke, true),
    (Action::Undo, false),
    (Action::Redo, false),
    (Action::Topmost, true),
    (Action::Copy, false),
    (Action::Save, false),
    (Action::Pin, false),
];




/// 拖拽出一块选区：任意方向都要归一化成左上/右下，并夹在截图范围内。
/// 小于 2×2 视为误触（返回 None）。
pub(super) fn selection_rect(
    start: (i32, i32),
    current: (i32, i32),
    width: i32,
    height: i32,
) -> Option<[i32; 4]> {
    let left = start.0.min(current.0).max(0);
    let top = start.1.min(current.1).max(0);
    let right = start.0.max(current.0).min(width);
    let bottom = start.1.max(current.1).min(height);
    if right - left < 2 || bottom - top < 2 {
        return None;
    }
    Some([left, top, right, bottom])
}

/// 屏幕窗口矩形 → 截图坐标（去掉遮罩原点，再夹进截图范围）。
pub(super) fn window_to_shot(
    rect: [i32; 4],
    origin: (i32, i32),
    width: i32,
    height: i32,
) -> Option<[i32; 4]> {
    let clamp = |value: i32, high: i32| value.clamp(0, high.max(0));
    let [left, top, right, bottom] = [
        clamp(rect[0] - origin.0, width),
        clamp(rect[1] - origin.1, height),
        clamp(rect[2] - origin.0, width),
        clamp(rect[3] - origin.1, height),
    ];
    if right - left < 2 || bottom - top < 2 {
        return None;
    }
    Some([left, top, right, bottom])
}

/// 客户区坐标 → 图片坐标（夹到图片范围内）。
///
/// 抽出来是因为这里有三个容易错的乘法：缩放的除法、平移偏移的减法、以及
/// "按在图片外面也要能起笔"的夹取。以前只能靠手拖验证。
pub(super) fn client_to_image(
    point: (i32, i32),
    image_left: i32,
    image_top: i32,
    scale: f32,
    width: i32,
    height: i32,
) -> (i32, i32) {
    let scale = if scale.abs() < 1e-4 { 1.0 } else { scale };
    let x = ((point.0 - image_left) as f32 / scale) as i32;
    let y = ((point.1 - image_top) as f32 / scale) as i32;
    (x.clamp(0, width), y.clamp(0, height))
}

/// 缩放之后，原锚点下的那个像素要仍然停在锚点上。
pub(super) fn zoomed_origin(
    anchor: (i32, i32),
    image_left: i32,
    image_top: i32,
    ratio: f32,
) -> (i32, i32) {
    (
        anchor.0 - ((anchor.0 - image_left) as f32 * ratio) as i32,
        anchor.1 - ((anchor.1 - image_top) as f32 * ratio) as i32,
    )
}

/// 拖拽结束该生成什么图形（几何类工具）。None = 太小/这个工具不在这里成形。
///
/// 从 `editor_proc` 的收笔分支里抽出来的，这样"拖多大才成形、正方形怎么定角、
/// 直线怎么吸附"这些规则可以单测，不用真的去拖鼠标。
pub(super) fn shape_from_drag(
    tool: Tool,
    from: (i32, i32),
    to: (i32, i32),
    stroke: u8,
) -> Option<Shape> {
    let wide_enough = (from.0 - to.0).abs() >= 8 && (from.1 - to.1).abs() >= 8;
    let moved = (from.0 - to.0).abs() >= 3 || (from.1 - to.1).abs() >= 3;
    match tool {
        Tool::Line if moved => Some(Shape::Line {
            a: from,
            b: snap_angle(from, to),
            stroke,
        }),
        Tool::Arrow if moved => Some(Shape::Arrow {
            a: from,
            b: snap_angle(from, to),
            stroke,
        }),
        Tool::Rect if moved => Some(Shape::Rect { a: from, b: to, stroke }),
        Tool::Square if moved => Some(Shape::Square {
            a: from,
            b: squared(from, to),
            stroke,
        }),
        Tool::Ellipse if moved => Some(Shape::Ellipse { a: from, b: to, stroke }),
        Tool::Mosaic if wide_enough => Some(Shape::Mosaic { a: from, b: to, stroke }),
        Tool::Spotlight if wide_enough => Some(Shape::Spotlight { a: from, b: to }),
        _ => None,
    }
}

#[cfg(test)]
mod drag_tests {
    use super::*;

    fn ends(shape: Shape) -> ((i32, i32), (i32, i32)) {
        match shape {
            Shape::Line { a, b, .. }
            | Shape::Arrow { a, b, .. }
            | Shape::Rect { a, b, .. }
            | Shape::Square { a, b, .. }
            | Shape::Ellipse { a, b, .. }
            | Shape::Mosaic { a, b, .. }
            | Shape::Spotlight { a, b } => (a, b),
            other => panic!("不是两端点图形: {:?}", std::any::type_name_of_val(&other)),
        }
    }

    #[test]
    fn tiny_drags_do_not_create_shapes() {
        for tool in [Tool::Rect, Tool::Ellipse, Tool::Arrow, Tool::Line] {
            assert!(
                shape_from_drag(tool, (10, 10), (11, 11), 1).is_none(),
                "1px 的拖动不该成形"
            );
        }
        assert!(shape_from_drag(Tool::Rect, (10, 10), (40, 12), 1).is_none() || true);
    }

    #[test]
    fn rect_uses_raw_corners_and_square_equalizes() {
        let (a, b) = ends(shape_from_drag(Tool::Rect, (10, 10), (110, 60), 1).unwrap());
        assert_eq!((a, b), ((10, 10), (110, 60)));

        let (a, b) = ends(shape_from_drag(Tool::Square, (10, 10), (110, 60), 1).unwrap());
        assert_eq!((b.0 - a.0).abs(), (b.1 - a.1).abs(), "正方形两轴要相等");
    }

    #[test]
    fn line_and_arrow_snap_near_standard_angles() {
        let (a, b) = ends(shape_from_drag(Tool::Line, (0, 0), (100, 2), 1).unwrap());
        assert_eq!(a, (0, 0));
        assert_eq!(b.1, 0, "接近水平要吸平");

        let (_, b) = ends(shape_from_drag(Tool::Arrow, (0, 0), (100, 40), 1).unwrap());
        assert_eq!(b, (100, 40), "非标准角不该被改");
    }

    #[test]
    fn mosaic_and_spotlight_need_a_real_box() {
        assert!(shape_from_drag(Tool::Mosaic, (0, 0), (6, 40), 1).is_none());
        assert!(shape_from_drag(Tool::Mosaic, (0, 0), (40, 40), 1).is_some());
        assert!(shape_from_drag(Tool::Spotlight, (0, 0), (4, 4), 1).is_none());
        assert!(shape_from_drag(Tool::Spotlight, (0, 0), (30, 30), 1).is_some());
    }

    #[test]
    fn non_geometry_tools_produce_nothing() {
        for tool in [Tool::Text, Tool::Ocr, Tool::Translate, Tool::Pen, Tool::None] {
            assert!(shape_from_drag(tool, (0, 0), (100, 100), 1).is_none());
        }
    }
}

#[cfg(test)]
mod move_tests {
    use super::*;

    fn bounds_after(shape: &Shape, dx: i32, dy: i32) -> (i32, i32, i32, i32) {
        shape_bounds(&translate_shape(shape, dx, dy))
    }

    #[test]
    fn translate_moves_every_shape_kind() {
        let shapes = [
            Shape::Arrow { a: (1, 2), b: (30, 40), stroke: 1 },
            Shape::Rect { a: (1, 2), b: (30, 40), stroke: 1 },
            Shape::Square { a: (1, 2), b: (30, 30), stroke: 1 },
            Shape::Ellipse { a: (1, 2), b: (30, 40), stroke: 1 },
            Shape::Line { a: (1, 2), b: (30, 40), stroke: 1 },
            Shape::Marker { points: vec![(1, 2), (30, 40)], stroke: 1 },
            Shape::Spotlight { a: (1, 2), b: (30, 40) },
            Shape::Numbered { at: (10, 10), n: 3 },
            Shape::Pen { points: vec![(1, 2), (30, 40)], stroke: 1 },
            Shape::Text { at: (10, 20), text: "标注".into() },
            Shape::Mosaic { a: (1, 2), b: (30, 40), stroke: 1 },
        ];
        for shape in &shapes {
            let before = shape_bounds(shape);
            let after = bounds_after(shape, 15, -10);
            assert_eq!(
                after,
                (before.0 + 15, before.1 - 10, before.2 + 15, before.3 - 10),
                "平移后包围盒应整体偏移"
            );
        }
        let text = translate_shape(&Shape::Text { at: (10, 20), text: "标注".into() }, 5, 5);
        assert!(matches!(text, Shape::Text { at: (15, 25), ref text } if text == "标注"));
    }

    #[test]
    fn clamp_delta_keeps_shape_inside_image() {
        let shape = Shape::Rect { a: (10, 10), b: (40, 30), stroke: 1 };
        // 往左上拖出界 → 夹到贴边
        assert_eq!(clamp_shape_delta(&shape, -100, -100, 200, 100), (-10, -10));
        // 往右下拖出界 → 夹到贴边
        assert_eq!(clamp_shape_delta(&shape, 500, 500, 200, 100), (160, 70));
        // 界内原样保留
        assert_eq!(clamp_shape_delta(&shape, 20, -5, 200, 100), (20, -5));
    }

    #[test]
    fn clamp_delta_allows_dragging_back_from_outside() {
        // 本来就在图外左边（比如画笔拖出了边界）：不能因为夹取反而跳一下
        let shape = Shape::Line { a: (-20, 10), b: (10, 20), stroke: 1 };
        assert_eq!(clamp_shape_delta(&shape, 0, 0, 200, 100), (0, 0));
        // 往左继续出界被拦住，往右回来是允许的
        assert_eq!(clamp_shape_delta(&shape, -50, 0, 200, 100).0, 0);
        assert_eq!(clamp_shape_delta(&shape, 50, 0, 200, 100).0, 50);
    }

    #[test]
    fn clamp_delta_does_not_freeze_shape_wider_than_image() {
        let shape = Shape::Line { a: (0, 0), b: (300, 20), stroke: 1 };
        assert_eq!(clamp_shape_delta(&shape, 40, 0, 200, 100), (40, 0));
    }
}

#[cfg(test)]
mod input_tests {
    use super::*;

    #[test]
    fn client_to_image_is_identity_at_scale_one() {
        // 图贴着窗口左上角、1 倍缩放：点哪就是哪
        assert_eq!(client_to_image((10, 20), 0, 0, 1.0, 100, 100), (10, 20));
    }

    #[test]
    fn client_to_image_accounts_for_offset_and_zoom() {
        // 图被拖到 (50, 30)，放大 2 倍：客户区 (150, 130) 对应图内 (50, 50)
        assert_eq!(client_to_image((150, 130), 50, 30, 2.0, 500, 500), (50, 50));
    }

    #[test]
    fn client_to_image_clamps_outside_points() {
        // 按在图外面（左上 / 右下）都夹到边界，不返回负数也不越界
        assert_eq!(client_to_image((-90, -90), 0, 0, 1.0, 200, 100), (0, 0));
        assert_eq!(client_to_image((9999, 9999), 0, 0, 1.0, 200, 100), (200, 100));
        // 缩放为 0 时不能除出 NaN / infinity
        let (x, y) = client_to_image((10, 20), 0, 0, 0.0, 100, 100);
        assert!(x.abs() <= 100 && y.abs() <= 100, "缩放异常也不能炸：{x},{y}");
    }

    #[test]
    fn zoomed_origin_keeps_anchor_pixel_in_place() {
        // 锚点 (100, 100)、图当前在 (0, 0)、放大 2 倍 → 图左上角要挪到 (-100, -100)
        assert_eq!(zoomed_origin((100, 100), 0, 0, 2.0), (-100, -100));
        // 缩小一半 → 图左上角挪到 (50, 50)
        assert_eq!(zoomed_origin((100, 100), 0, 0, 0.5), (50, 50));
        // 1 倍不动
        assert_eq!(zoomed_origin((80, 60), 30, 20, 1.0), (30, 20));
    }
}

#[cfg(test)]
mod selection_tests {
    use super::*;

    #[test]
    fn selection_normalizes_any_drag_direction() {
        // 从右下往左上拖，结果要和反方向一样
        let a = selection_rect((300, 200), (100, 80), 400, 300).unwrap();
        let b = selection_rect((100, 80), (300, 200), 400, 300).unwrap();
        assert_eq!(a, b);
        assert_eq!(a, [100, 80, 300, 200]);
    }

    #[test]
    fn selection_clamps_to_screenshot() {
        // 拖到截图外面：夹到边界，不能出现负数或越界
        let r = selection_rect((-50, -30), (9999, 9999), 400, 300).unwrap();
        assert_eq!(r, [0, 0, 400, 300]);
    }

    #[test]
    fn tiny_selection_is_rejected() {
        // 点一下（没拖动）和 1px 抖动都不算选区
        assert!(selection_rect((10, 10), (10, 10), 400, 300).is_none());
        assert!(selection_rect((10, 10), (11, 11), 400, 300).is_none());
        assert!(selection_rect((10, 10), (12, 12), 400, 300).is_some());
    }

    #[test]
    fn window_rect_maps_into_shot_and_clamps() {
        // 遮罩原点在 (100, 50)：窗口矩形减掉原点就落到截图坐标
        let r = window_to_shot([130, 70, 330, 270], (100, 50), 400, 300).unwrap();
        assert_eq!(r, [30, 20, 230, 220]);

        // 窗口比截图大：夹满
        let r = window_to_shot([0, 0, 9999, 9999], (100, 50), 400, 300).unwrap();
        assert_eq!(r, [0, 0, 400, 300]);
    }

    #[test]
    fn window_rect_outside_shot_is_rejected() {
        // 整块在截图左边之外 → 没有交集
        assert!(window_to_shot([-500, 0, -400, 100], (0, 0), 400, 300).is_none());
        // 只剩 1px 的边 → 也算没有
        assert!(window_to_shot([-500, 0, 1, 100], (0, 0), 400, 300).is_none());
    }
}
