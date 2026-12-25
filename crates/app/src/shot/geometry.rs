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
        Shape::Text { at, text } => (
            at.0,
            at.1,
            at.0 + text_shape_width(text),
            at.1 + text_shape_height(),
        ),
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


/// 文字标注的宽高（图片坐标）。
/// 宽度用真实 GDI 字体量（和绘制用同一字号/DPI），宽字符 `W`、窄字符 `i` 不再被一刀切估算。
/// 注意不能再用固定 80 图片像素当最小宽：那会让短文字离右边缘 80px 就夹住（高倍缩放下
/// 屏幕上是几百像素空档），命中框也会大得离谱；短文字的易点范围放到 `shape_hit` 里按显示像素补。
fn text_shape_width(text: &str) -> i32 {
    super::measured_text_size(text).0.max(1)
}

/// 文字实际行高（图片坐标）：按 GDI 实测（12pt 字体在 96 DPI 下 cy 约 19px）。
/// 不能像旧版那样固定写 24：那会让竖排夹取留出图片空档（600% 时屏幕上是几十像素），
/// 短文字贴不到底边；点击的「易点高度」在 `shape_hit` 里按显示像素另补。
fn text_shape_height() -> i32 {
    super::measured_text_height().max(1)
}

fn distance_to_segment(point: (i32, i32), a: (i32, i32), b: (i32, i32)) -> f32 {
    let (px, py) = (point.0 as f32, point.1 as f32);
    let (ax, ay) = (a.0 as f32, a.1 as f32);
    let (dx, dy) = ((b.0 - a.0) as f32, (b.1 - a.1) as f32);
    let length_sq = dx * dx + dy * dy;
    if length_sq < 1e-6 {
        return ((px - ax).powi(2) + (py - ay).powi(2)).sqrt();
    }
    let t = (((px - ax) * dx + (py - ay) * dy) / length_sq).clamp(0.0, 1.0);
    let (cx, cy) = (ax + t * dx, ay + t * dy);
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
}

fn point_in_triangle(p: (i32, i32), a: (i32, i32), b: (i32, i32), c: (i32, i32)) -> bool {
    let cross = |o: (i32, i32), u: (i32, i32), v: (i32, i32)| -> i64 {
        (u.0 - o.0) as i64 * (v.1 - o.1) as i64 - (u.1 - o.1) as i64 * (v.0 - o.0) as i64
    };
    let d1 = cross(a, b, p);
    let d2 = cross(b, c, p);
    let d3 = cross(c, a, p);
    let has_neg = d1 < 0 || d2 < 0 || d3 < 0;
    let has_pos = d1 > 0 || d2 > 0 || d3 > 0;
    !(has_neg && has_pos)
}

fn polyline_hit(points: &[(i32, i32)], at: (i32, i32), tolerance: f32) -> bool {
    if points.is_empty() {
        return false;
    }
    if points.len() == 1 {
        return distance_to_segment(at, points[0], points[0]) <= tolerance;
    }
    points
        .windows(2)
        .any(|pair| distance_to_segment(at, pair[0], pair[1]) <= tolerance)
}

/// 箭头除了线身还有一整个三角形箭头：只测线身的话，点箭头翅膀/尾部会选不中。
/// 箭头尺寸和 draw_arrow 同步（显示像素再除回图片坐标）。
fn arrowhead_hit(
    a: (i32, i32),
    b: (i32, i32),
    stroke: u8,
    at: (i32, i32),
    tolerance: f32,
    scale: f32,
) -> bool {
    let dx = (b.0 - a.0) as f32;
    let dy = (b.1 - a.1) as f32;
    let length = (dx * dx + dy * dy).sqrt();
    if length < 1e-3 {
        return false;
    }
    let (ux, uy) = (dx / length, dy / length);
    let scale = if scale.abs() < 1e-4 { 1.0 } else { scale.abs() };
    let width = super::stroke_width(scale, stroke) as f32;
    let head = (width * 4.5).max(10.0) / scale;
    let spread = 0.42;
    let (bx, by) = (b.0 as f32, b.1 as f32);
    let round = |p: (f32, f32)| (p.0.round() as i32, p.1.round() as i32);
    let p2 = round((bx - ux * head + uy * head * spread, by - uy * head - ux * head * spread));
    let p3 = round((bx - ux * head - uy * head * spread, by - uy * head + ux * head * spread));
    // 整个箭头三角形都算命中（低缩放时箭头在图片坐标里很大，只测边会漏掉中间）
    point_in_triangle(at, b, p2, p3)
        || distance_to_segment(at, b, p2) <= tolerance
        || distance_to_segment(at, b, p3) <= tolerance
        || distance_to_segment(at, p2, p3) <= tolerance
}

/// 线条类描边的命中容差（图片坐标）：显示留白 pad + 半个实际显示线宽。
/// `stroke_width` 有 2 显示像素的下限，低倍缩放时半宽换算回图片坐标会变大，不能简单写 factor。
fn stroke_hit_tolerance(pad: i32, stroke: u8, scale: f32) -> f32 {
    let factor = super::STROKE_FACTORS[stroke.min(2) as usize];
    let width_display = ((2.0 * factor) * scale).round().max(2.0);
    pad as f32 + width_display / (2.0 * scale.abs().max(1e-4))
}

/// 高亮笔更粗：画笔画宽是 `9 * STROKE_FACTORS[stroke]`（显示像素，最小 4 显示像素）。
/// 低倍缩放到下限时半宽在图片坐标里会变大，也要按实际显示线宽换算。
fn marker_hit_tolerance(pad: i32, stroke: u8, scale: f32) -> f32 {
    let factor = super::STROKE_FACTORS[stroke.min(2) as usize];
    // 和 draw_marker 一样先取整数笔宽（GDI 笔宽是整数），不能用未截断的浮点宽度，
    // 否则高亮笔边缘会多出不到 1 显示像素的命中区，点在笔迹外也能选中
    let width_display = (((9.0 * factor).round() * scale).max(4.0) as i32) as f32;
    pad as f32 + width_display / (2.0 * scale.abs().max(1e-4))
}

/// 命中判定：直线 / 箭头 / 画笔 / 高亮按真实几何算，不能拿包围盒凑合——
/// 斜线的包围盒很大，点空白处也会把线拖走或删掉。
pub(super) fn shape_hit(shape: &Shape, at: (i32, i32), pad: i32, scale: f32) -> bool {
    match shape {
        Shape::Line { a, b, stroke } => {
            distance_to_segment(at, *a, *b) <= stroke_hit_tolerance(pad, *stroke, scale)
        }
        Shape::Arrow { a, b, stroke } => {
            let tolerance = stroke_hit_tolerance(pad, *stroke, scale);
            distance_to_segment(at, *a, *b) <= tolerance
                || arrowhead_hit(*a, *b, *stroke, at, tolerance, scale)
        }
        Shape::Pen { points, stroke } => {
            polyline_hit(points, at, stroke_hit_tolerance(pad, *stroke, scale))
        }
        Shape::Marker { points, stroke } => {
            polyline_hit(points, at, marker_hit_tolerance(pad, *stroke, scale))
        }
        Shape::Text { at: pos, text } => {
            // 短文字的点击范围按「显示像素」给一个最小宽度（40 逻辑像素）/高度（24 逻辑像素），
            // 并跟着缩放换算回图片坐标；不能用固定图片像素，放大到 600% 会变成几百像素的大框，
            // 缩小到 20% 时又只剩几像素高。
            let ui = super::ui_scale().max(0.5);
            let scale_abs = scale.abs().max(1e-4);
            let natural_w = text_shape_width(text) as f32;
            let natural_h = text_shape_height() as f32;
            let hit_w = natural_w.max(40.0 * ui / scale_abs);
            let hit_h = natural_h.max(24.0 * ui / scale_abs);
            let p = pad as f32;
            // 最小命中框以真实文字为中心向四周扩，不能只往右/下扩：
            // 原来短文字左边和上边几乎没有额外命中区，从左侧抓很难点中
            let hit_left = pos.0 as f32 + natural_w / 2.0 - hit_w / 2.0;
            let hit_top = pos.1 as f32 + natural_h / 2.0 - hit_h / 2.0;
            at.0 as f32 >= hit_left - p
                && at.0 as f32 <= hit_left + hit_w + p
                && at.1 as f32 >= hit_top - p
                && at.1 as f32 <= hit_top + hit_h + p
        }
        Shape::Numbered { at: center, .. } => {
            let dx = (at.0 - center.0) as f32;
            let dy = (at.1 - center.1) as f32;
            // 画序号时半径有 7 显示像素的下限；缩放很小时图片坐标半径会远大于 12
            let radius = super::numbered_radius(scale);
            (dx * dx + dy * dy).sqrt() <= radius + pad as f32
        }
        _ => {
            // 只有真正按包围盒命中的形状才量 bounds；文字/线条等在上面的分支已精确判定，
            // 不用每帧再为它们做文字测量、包围盒计算
            let (left, top, right, bottom) = shape_bounds(shape);
            // 矩形/正方形/椭圆是描边图形：粗线在高倍缩放下半宽能到图片坐标 3px，
            // 只按 6 显示像素留白会点不中描边外半圈，命中框必须加上实际半线宽
            let tolerance = match shape {
                Shape::Rect { stroke, .. }
                | Shape::Square { stroke, .. }
                | Shape::Ellipse { stroke, .. } => stroke_hit_tolerance(pad, *stroke, scale),
                _ => pad as f32,
            };
            at.0 as f32 >= left as f32 - tolerance
                && at.0 as f32 <= right as f32 + tolerance
                && at.1 as f32 >= top as f32 - tolerance
                && at.1 as f32 <= bottom as f32 + tolerance
        }
    }
}

pub(super) fn shape_at(editor: &Editor, at: (i32, i32)) -> Option<usize> {
    // 命中留白按 6 个「显示像素」换算成图片坐标：放大到 600% 不会隔老远就抓住标注，
    // 缩小到 20% 时细线也还有点得中的范围
    // 注意不能给上限卡 80 图片像素：超长滚动截图缩小后 scale 可能只有 0.01，
    // 80 图片像素只有 0.8 显示像素，线根本没法定中；按显示像素换算不设小上限。
    let pad = (6.0 / editor.scale.abs().max(1e-4))
        .round()
        .max(1.0) as i32;
    for (index, shape) in editor.shapes.iter().enumerate().rev() {
        if shape_hit(shape, at, pad, editor.scale) {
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

/// 顺时针转 90° 后的形状（坐标仍是图片坐标）：和底图用同一个映射。
/// `width`/`height` 是旋转前的底图宽高（旋转后宽高互换），文字块要用它们重新摆位。
pub(super) fn rotate_shape(shape: &Shape, width: i32, height: i32) -> Shape {
    // 像素坐标用 (h-1-y, x)；闭合区域（矩形/椭圆/马赛克/聚光灯）的右下角是
    // 排他边界，必须用 (h-y, x) 才能让旋转后的包围盒刚好是原区域的 90° 旋转。
    // 以前所有图形都用像素映射，矩形/椭圆整体会向左偏 1px，贴边时右边还被裁掉 1px。
    let pixel_map = |point: (i32, i32)| {
        (
            (height - 1 - point.1).clamp(0, (height - 1).max(0)),
            point.0.clamp(0, (width - 1).max(0)),
        )
    };
    let edge_map = |point: (i32, i32)| (height - point.1, point.0);
    match shape {
        Shape::Arrow { a, b, stroke } => Shape::Arrow {
            a: pixel_map(*a),
            b: pixel_map(*b),
            stroke: *stroke,
        },
        Shape::Rect { a, b, stroke } => Shape::Rect {
            a: edge_map(*a),
            b: edge_map(*b),
            stroke: *stroke,
        },
        Shape::Square { a, b, stroke } => Shape::Square {
            a: edge_map(*a),
            b: edge_map(*b),
            stroke: *stroke,
        },
        Shape::Ellipse { a, b, stroke } => Shape::Ellipse {
            a: edge_map(*a),
            b: edge_map(*b),
            stroke: *stroke,
        },
        Shape::Line { a, b, stroke } => Shape::Line {
            a: pixel_map(*a),
            b: pixel_map(*b),
            stroke: *stroke,
        },
        Shape::Marker { points, stroke } => Shape::Marker {
            points: points.iter().map(|point| pixel_map(*point)).collect(),
            stroke: *stroke,
        },
        Shape::Spotlight { a, b } => Shape::Spotlight {
            a: edge_map(*a),
            b: edge_map(*b),
        },
        Shape::Numbered { at, n } => Shape::Numbered {
            at: pixel_map(*at),
            n: *n,
        },
        Shape::Pen { points, stroke } => Shape::Pen {
            points: points.iter().map(|point| pixel_map(*point)).collect(),
            stroke: *stroke,
        },
        Shape::Text { at, text } => {
            // 文字是横着画的、不随图旋转；按左上角单点映射会让整块文字溢出新图被裁掉。
            // 把原文本框的右上角映射到新坐标，再收进新图范围：新宽=旧高，新高=旧宽。
            let new_w = height.max(0);
            let new_h = width.max(0);
            let text_w = text_shape_width(text).min(new_w);
            let text_h = text_shape_height().min(new_h);
            let x = (height - at.1 - text_w).clamp(0, (new_w - text_w).max(0));
            let y = at.0.clamp(0, (new_h - text_h).max(0));
            Shape::Text {
                at: (x, y),
                text: text.clone(),
            }
        }
        Shape::Mosaic { a, b, stroke } => Shape::Mosaic {
            a: edge_map(*a),
            b: edge_map(*b),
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
    scale: f32,
) -> (i32, i32) {
    // 序号在缩小显示时有最小 7px 半径（见 draw_numbered），换算回图片坐标会更大；
    // 夹取按实际可见半径算，别把它夹得贴边裁掉半个圆
    let (left, top, right, bottom) = match shape {
        Shape::Numbered { at, .. } => {
            let r = super::numbered_radius(scale).ceil() as i32;
            (at.0 - r, at.1 - r, at.0 + r, at.1 + r)
        }
        _ => shape_bounds(shape),
    };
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


/// 工具栏按钮是否显示：OCR 跟设置开关走，翻译看是否配了 Key。
/// 放在这里让宽度计算和实际绘制共用同一份规则（隐藏的按钮不能再白占窗口宽度）。
pub(super) fn action_visible(action: Action, ocr_on: bool, translate_on: bool) -> bool {
    match action {
        Action::Tool(Tool::Ocr) => ocr_on,
        Action::Tool(Tool::Translate) => translate_on,
        _ => true,
    }
}

/// 按当前可见按钮算的工具栏自然宽度（纯函数，方便测试两种开关状态）
pub(super) fn toolbar_width_for(ocr_on: bool, translate_on: bool) -> i32 {
    let items: Vec<(Action, bool)> = TOOLBAR_ITEMS
        .iter()
        .copied()
        .filter(|(action, _)| action_visible(*action, ocr_on, translate_on))
        .collect();
    let count = items.len() as i32;
    let item = s(30.0);
    let gap = s(2.0);
    let sep_w = s(11.0);
    let pad = s(6.0);
    let groups = items.iter().filter(|(_, sep)| *sep).count() as i32;
    count * item + (count - 1).max(0) * gap + groups * (sep_w + gap) + pad * 2
}

pub(super) fn toolbar_width() -> i32 {
    toolbar_width_for(super::ocr_enabled(), super::translate_enabled())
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

/// 客户区坐标 → 图片坐标；点在图片外面就返回 None（不像 `client_to_image` 那样夹到边上）。
/// 移动命中判定必须用这个：不然点在图片外的留白里，会被夹成边缘坐标而抓住贴边的标注。
pub(super) fn client_to_image_checked(
    point: (i32, i32),
    image_left: i32,
    image_top: i32,
    scale: f32,
    width: i32,
    height: i32,
) -> Option<(i32, i32)> {
    if scale.abs() < 1e-4 {
        return None;
    }
    let x = ((point.0 - image_left) as f32 / scale).floor() as i32;
    let y = ((point.1 - image_top) as f32 / scale).floor() as i32;
    // 图片像素范围是 [0, width) / [0, height)：正好落在右/下边界外侧那一个像素也要算图外
    if x >= 0 && x < width && y >= 0 && y < height {
        Some((x, y))
    } else {
        None
    }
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
        assert!(
            shape_from_drag(Tool::Rect, (10, 10), (40, 12), 1).is_some(),
            "矩形只要求一个轴移动 >=3，扁矩形也应成形（不要用 || true 把断言废掉）"
        );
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
        assert_eq!(clamp_shape_delta(&shape, -100, -100, 200, 100, 1.0), (-10, -10));
        // 往右下拖出界 → 夹到贴边
        assert_eq!(clamp_shape_delta(&shape, 500, 500, 200, 100, 1.0), (160, 70));
        // 界内原样保留
        assert_eq!(clamp_shape_delta(&shape, 20, -5, 200, 100, 1.0), (20, -5));
    }

    #[test]
    fn clamp_delta_allows_dragging_back_from_outside() {
        // 本来就在图外左边（比如画笔拖出了边界）：不能因为夹取反而跳一下
        let shape = Shape::Line { a: (-20, 10), b: (10, 20), stroke: 1 };
        assert_eq!(clamp_shape_delta(&shape, 0, 0, 200, 100, 1.0), (0, 0));
        // 往左继续出界被拦住，往右回来是允许的
        assert_eq!(clamp_shape_delta(&shape, -50, 0, 200, 100, 1.0).0, 0);
        assert_eq!(clamp_shape_delta(&shape, 50, 0, 200, 100, 1.0).0, 50);
    }

    #[test]
    fn clamp_delta_does_not_freeze_shape_wider_than_image() {
        let shape = Shape::Line { a: (0, 0), b: (300, 20), stroke: 1 };
        assert_eq!(clamp_shape_delta(&shape, 40, 0, 200, 100, 1.0), (40, 0));
    }

    #[test]
    fn short_text_can_move_near_right_edge_and_hitbox_scales_with_zoom() {
        let dpi = super::ui_scale().max(0.5);
        let text = Shape::Text { at: (10, 10), text: "A".into() };
        let w = shape_bounds(&text).2 - 10;
        let h = shape_bounds(&text).3 - 10;
        // 300x200 的图：短文字应能拖到离右/下边缘只剩真实字宽/字高，而不是被隐形的最小框挡住
        let (dx, _) = clamp_shape_delta(&text, 500, 0, 300, 200, 1.0);
        assert_eq!(10 + w + dx, 300, "短文字能贴到右边缘");
        assert!(dx > 200, "不能再按 80 宽提前夹住: dx={dx}");
        assert!(w < (80.0 * dpi) as i32, "真实字宽应小于旧的最小 80 宽");
        let (_, dy) = clamp_shape_delta(&text, 0, 500, 300, 200, 1.0);
        assert_eq!(10 + h + dy, 200, "短文字也能贴到底边");
        assert_eq!(h, text_shape_height(), "夹取高度是 GDI 实测行高，不留旧 24px 的空档");
        assert!(
            h <= (24.0 * dpi).round() as i32,
            "行高不应超过旧版的 24*ui_scale: h={h} dpi={dpi}"
        );

        // 600% 放大时，短文字命中范围不能按旧 80x24 图片像素放大成几百像素
        let far = (10 + (80.0 * dpi) as i32, 20); // 旧框内、真实字和 40 逻辑像素命中区之外
        assert!(
            !shape_hit(&text, far, 1, 6.0),
            "高倍缩放下短文字右侧远处不应命中: {far:?}"
        );
        let far_below = (10 + w / 2, 10 + h + 2);
        assert!(
            !shape_hit(&text, far_below, 1, 6.0),
            "高倍缩放下短文字下方远处不应命中: {far_below:?}"
        );
        let near = (10 + w, 20);
        assert!(shape_hit(&text, near, 1, 6.0), "真实字右侧附近仍要能点中");
    }

    #[test]
    fn numbered_clamp_uses_visible_radius_at_low_zoom() {
        // 缩小到 0.138 倍时红圈半径约 7/0.138≈51 图片像素；夹取不能用 ±12
        let shape = Shape::Numbered { at: (60, 60), n: 1 };
        // 往左最多只能拖到圆心 x=51：dx = -9（边界 0..200）
        assert_eq!(clamp_shape_delta(&shape, -100, 0, 200, 100, 0.138).0, -9);
        // 放大到 6 倍：半径回到 11（最小显示半径不再生效），往左最多拖 -49
        assert_eq!(clamp_shape_delta(&shape, -100, 0, 200, 100, 6.0).0, -49);
    }
}

#[cfg(test)]
mod hit_tests {
    use super::*;

    #[test]
    fn line_arrow_pen_hit_only_near_their_stroke() {
        let line = Shape::Line { a: (0, 0), b: (100, 100), stroke: 0 };
        assert!(shape_hit(&line, (50, 50), 6, 1.0), "线上要能点中");
        assert!(shape_hit(&line, (52, 50), 6, 1.0), "线附近要能点中");
        assert!(!shape_hit(&line, (100, 0), 6, 1.0), "包围盒空角不算点中");
        let arrow = Shape::Arrow { a: (0, 100), b: (100, 0), stroke: 1 };
        assert!(shape_hit(&arrow, (50, 50), 6, 1.0));
        assert!(shape_hit(&arrow, (93, 18), 6, 1.0), "箭头翅膀也要能点中");
        assert!(shape_hit(&arrow, (94, 11), 6, 1.0), "箭头三角形内部也要能点中");
        assert!(!shape_hit(&arrow, (65, 65), 6, 1.0));
        assert!(!shape_hit(&arrow, (0, 0), 6, 1.0));
        let pen = Shape::Pen { points: vec![(0, 0), (100, 0)], stroke: 0 };
        assert!(shape_hit(&pen, (50, 4), 6, 1.0));
        assert!(!shape_hit(&pen, (50, 40), 6, 1.0));
        let marker = Shape::Marker { points: vec![(10, 10), (10, 90)], stroke: 2 };
        assert!(shape_hit(&marker, (25, 50), 6, 1.0), "粗高亮笔要按笔宽放宽");
        assert!(!shape_hit(&marker, (60, 50), 6, 1.0));
        // 150% 时粗高亮笔画出来是 40 显示像素（半宽 13.33 图片像素），
        // 点 (23,47) 到端点 (10,50) 距离≈13.34 已在笔迹外；旧容差用未截断的 40.5 会误判命中
        let thick = Shape::Marker { points: vec![(10, 50), (10, 90)], stroke: 2 };
        assert!(!shape_hit(&thick, (23, 47), 0, 1.5));
    }

    #[test]
    fn box_shapes_still_hit_inside() {
        let rect = Shape::Rect { a: (10, 10), b: (60, 50), stroke: 0 };
        assert!(shape_hit(&rect, (30, 30), 6, 1.0));
        assert!(!shape_hit(&rect, (100, 30), 6, 1.0));
        // 300% 下粗描边画出来 18 显示像素宽（图片半宽 3px）：点在描边外半圈也要能选中，
        // 旧逻辑只按 6 显示像素留白（图片 2px），(30,7) 会落空
        let thick = Shape::Rect { a: (10, 10), b: (60, 50), stroke: 2 };
        assert!(shape_hit(&thick, (30, 7), 2, 3.0));
        assert!(!shape_hit(&thick, (30, 4), 2, 3.0));
        let mosaic = Shape::Mosaic { a: (0, 0), b: (20, 20), stroke: 0 };
        assert!(shape_hit(&mosaic, (10, 10), 6, 1.0));
        let numbered = Shape::Numbered { at: (50, 50), n: 1 };
        assert!(shape_hit(&numbered, (55, 55), 6, 1.0));
        assert!(!shape_hit(&numbered, (70, 50), 6, 1.0));
        // 70% 时红圈按 round(11×0.7)=8 显示像素画，图片半径 8/0.7≈11.43；
        // 旧写法固定 11 图片像素，会把圆周内 (61,51)（距离≈11.05）漏掉
        assert!(shape_hit(&numbered, (61, 51), 0, 0.7));
        assert!(!shape_hit(&numbered, (62, 52), 0, 0.7));
    }

    #[test]
    fn hit_pad_tracks_zoom() {
        let mut editor = Editor::default();
        editor.shapes.push(Shape::Line {
            a: (0, 0),
            b: (100, 0),
            stroke: 0,
        });
        // 放大 6 倍：留白约 1 图片像素（=6 显示像素），离开 8px 不该抓到
        editor.scale = 6.0;
        assert!(shape_at(&editor, (50, 2)).is_some());
        assert!(shape_at(&editor, (50, 8)).is_none(), "高倍缩放不能隔老远选中");
        // 缩小到 20%：留白换算成约 30 图片像素
        editor.scale = 0.2;
        assert!(shape_at(&editor, (50, 20)).is_some(), "缩小时细线也要能点中");
        assert!(shape_at(&editor, (50, 50)).is_none());
        // 超长滚动截图 + 20% 缩放：scale 可能低到 0.01，6 显示像素 = 600 图片像素，
        // 不能被旧的 80 图片像素上限卡成 0.8 显示像素
        editor.scale = 0.01;
        assert!(shape_at(&editor, (50, 500)).is_some(), "极小 scale 下 5 显示像素也应命中");
        assert!(shape_at(&editor, (50, 710)).is_none(), "超过 6 显示像素留白 + 线半宽后应落空");
    }

    #[test]
    fn thick_stroke_hit_tolerance_scales_with_zoom() {
        // 粗线 stroke=2：实际显示半宽 = 18 显示像素；命中容差应为 pad(6) + 半宽 = 24 显示像素。
        let line = Shape::Line { a: (0, 0), b: (100, 0), stroke: 2 };
        // 100%：容差 6+3=9 图片像素（旧公式 12，多出 3px）
        assert!(shape_hit(&line, (50, 9), 6, 1.0));
        assert!(!shape_hit(&line, (50, 10), 6, 1.0));
        // 600%：pad=1，容差 1+3=4 图片像素=24 显示像素（旧公式 7 图片像素=42 显示像素）
        assert!(shape_hit(&line, (50, 4), 1, 6.0));
        assert!(!shape_hit(&line, (50, 5), 1, 6.0), "高倍下粗线不能从 30px 外抓走");

        // 高亮笔 stroke=2：画宽 27 图片像素（半宽 13.5），100% 容差 6+13.5=19.5；
        // 600% pad=1 → 14.5 图片像素（旧公式 13，连可见边缘都点不中）
        let marker = Shape::Marker { points: vec![(0, 0), (0, 100)], stroke: 2 };
        assert!(shape_hit(&marker, (19, 50), 6, 1.0));
        assert!(!shape_hit(&marker, (20, 50), 6, 1.0));
        assert!(shape_hit(&marker, (14, 50), 1, 6.0));
        assert!(!shape_hit(&marker, (15, 50), 1, 6.0));

        // 低倍缩放（20%）：线宽/高亮都有最小显示宽度，换算回图片坐标后容差要跟着变大，
        // 不能还按 1*factor / 4.5*factor 图片像素算（那样可见边缘会点不中）
        let thin = Shape::Line { a: (0, 0), b: (100, 0), stroke: 0 };
        // 最小 2 显示像素宽 → 半宽 1 显示 px = 5 图片 px；pad=30 → 35 图片 px（=7 显示 px）
        assert!(shape_hit(&thin, (50, 35), 30, 0.2), "低倍下细线可见边缘要能点中");
        assert!(!shape_hit(&thin, (50, 36), 30, 0.2));
        let thin_marker = Shape::Marker { points: vec![(0, 0), (0, 100)], stroke: 0 };
        // 最小 4 显示像素宽 → 半宽 2 显示 px = 10 图片 px；pad=30 → 40 图片 px（=8 显示 px）
        assert!(shape_hit(&thin_marker, (40, 50), 30, 0.2), "低倍下高亮可见边缘要能点中");
        assert!(!shape_hit(&thin_marker, (41, 50), 30, 0.2));
    }

    #[test]
    fn numbered_hit_tracks_min_screen_radius_at_low_zoom() {
        let mut editor = Editor::default();
        editor.shapes.push(Shape::Numbered { at: (100, 100), n: 1 });
        // 缩小到约 0.138 倍：红圈半径约 7/0.138≈51 图片像素，点圆内偏右 70px 仍要能选中
        editor.scale = 0.138;
        assert!(shape_at(&editor, (170, 100)).is_some(), "缩小时圆内要点得中");
        assert!(shape_at(&editor, (220, 100)).is_none());
        // 放大到 6 倍：半径就是 11 图片像素 + 留白
        editor.scale = 6.0;
        assert!(shape_at(&editor, (112, 100)).is_some());
        assert!(shape_at(&editor, (115, 100)).is_none());
    }

    #[test]
    fn text_bounds_use_real_font_and_grow_with_long_text() {
        let dpi = super::ui_scale().max(0.5);
        let min_w = (80.0 * dpi).round() as i32;
        let tall = text_shape_height();
        assert_eq!(tall, super::super::measured_text_height(), "文字行高用 GDI 实测值");
        assert!(tall >= (16.0 * dpi).round() as i32, "行高至少要覆盖 16px 字号");
        let short = Shape::Text { at: (10, 10), text: "A".into() };
        let short_bounds = shape_bounds(&short);
        assert_eq!(
            (short_bounds.0, short_bounds.1, short_bounds.3),
            (10, 10, 10 + tall),
            "短文字的行高不变"
        );
        assert!(
            short_bounds.2 > 10 && short_bounds.2 < 10 + min_w,
            "短文字包围盒按真实字宽，不再虚占 80 宽: {:?}",
            short_bounds
        );
        let long = Shape::Text { at: (10, 10), text: "a".repeat(30) };
        let (left, top, right, bottom) = shape_bounds(&long);
        assert_eq!((left, top, bottom), (10, 10, 10 + tall));
        assert!(right > 10 + min_w, "长文字宽度要超过最小留白");
        assert!(
            shape_hit(&long, (right - 4, 20), 6, 1.0),
            "长文字末尾也要能点中"
        );
        // 真实字体下宽字符 / 窄字符宽度必须拉开，不能一样宽
        let wide = Shape::Text { at: (0, 0), text: "WWWWWWWWWW".into() };
        let narrow = Shape::Text { at: (0, 0), text: "iiiiiiiiii".into() };
        let wide_w = shape_bounds(&wide).2;
        let narrow_w = shape_bounds(&narrow).2;
        assert!(wide_w > narrow_w, "W 串应比 i 串宽：{wide_w} vs {narrow_w}");
        let cjk = Shape::Text { at: (0, 0), text: "中文标注测试呀".into() };
        assert!(
            shape_bounds(&cjk).2 > min_w,
            "7 个汉字应比最小留白宽"
        );
    }

    #[test]
    fn checked_conversion_rejects_points_outside_image() {
        // 图在 (50, 30)，放大 2 倍，500x500
        assert_eq!(
            client_to_image_checked((150, 130), 50, 30, 2.0, 500, 500),
            Some((50, 50))
        );
        assert_eq!(
            client_to_image_checked((49, 130), 50, 30, 2.0, 500, 500),
            None,
            "左边界外一点点也不能被夹成 0"
        );
        assert_eq!(
            client_to_image_checked((150, 29), 50, 30, 2.0, 500, 500),
            None
        );
        assert_eq!(
            client_to_image_checked((150, 130), 50, 30, 0.0, 500, 500),
            None,
            "异常缩放不能当成命中"
        );
        // 图片像素 (0..499)，右下边界外侧那个像素不算图内
        assert_eq!(
            client_to_image_checked((50 + 500 * 2, 30 + 10), 50, 30, 2.0, 500, 500),
            None
        );
        assert_eq!(
            client_to_image_checked((50 + 499 * 2, 30 + 10), 50, 30, 2.0, 500, 500),
            Some((499, 5))
        );
    }

    #[test]
    fn rotate_shape_maps_every_kind() {
        let (w, h) = (100, 100);
        let rect = rotate_shape(&Shape::Rect { a: (1, 2), b: (30, 40), stroke: 1 }, w, h);
        // 旧范围 x1..29 / y2..39 占用的像素转到新图 x60..97 / y1..29，
        // 排他边界是 (60,1)-(98,30)；不能像像素映射那样整体左偏成 59..97
        assert_eq!(shape_bounds(&rect), (60, 1, 98, 30));
        let line = rotate_shape(&Shape::Line { a: (10, 20), b: (30, 40), stroke: 0 }, w, h);
        assert!(matches!(line, Shape::Line { a: (79, 10), b: (59, 30), .. }));
        let pen = rotate_shape(
            &Shape::Pen { points: vec![(0, 0), (5, 10)], stroke: 0 },
            w,
            h,
        );
        assert!(matches!(pen, Shape::Pen { ref points, .. } if points == &[(99, 0), (89, 5)]));
        // 文字不随图旋转：按右上角映射后再夹进新图，不能整块跑到图外
        let text_w = text_shape_width("标");
        let text_h = text_shape_height();
        let exp_x = (h - 6 - text_w).clamp(0, (h - text_w).max(0));
        let exp_y = 4.clamp(0, (w - text_h).max(0));
        let text = rotate_shape(&Shape::Text { at: (4, 6), text: "标".into() }, w, h);
        assert!(
            matches!(text, Shape::Text { at, ref text } if at == (exp_x, exp_y) && text == "标")
        );
        let numbered = rotate_shape(&Shape::Numbered { at: (10, 90), n: 2 }, w, h);
        assert!(matches!(numbered, Shape::Numbered { at: (9, 10), n: 2 }));
        let spotlight = rotate_shape(&Shape::Spotlight { a: (0, 0), b: (10, 20) }, w, h);
        assert_eq!(shape_bounds(&spotlight), (80, 0, 100, 10));
    }

    #[test]
    fn rotate_text_stays_inside_rotated_image() {
        // 400x200 的图，长文字放在左上；旋转后新图 200x400，文字不能从右边溢出
        let text = "中文标注测试呀";
        let rotated = rotate_shape(
            &Shape::Text { at: (10, 10), text: text.into() },
            400,
            200,
        );
        let (left, top, right, bottom) = shape_bounds(&rotated);
        assert!(left >= 0 && top >= 0, "旋转后文字左上不能为负");
        assert!(right <= 200, "旋转后文字不能超出新图宽度: {right}");
        assert!(bottom <= 400, "旋转后文字不能超出新图高度: {bottom}");
    }

    #[test]
    fn rotate_closed_shapes_keeps_edge_extent() {
        // 整图矩形 (0,0)-(40,30) 旋转后必须正好覆盖新的 30×40 整图，不能被裁掉 1px
        let full = rotate_shape(&Shape::Rect { a: (0, 0), b: (40, 30), stroke: 1 }, 40, 30);
        assert_eq!(shape_bounds(&full), (0, 0, 30, 40));
        // 原图右下角贴边的矩形：旋转后应贴新图右下角，left/top 不能变成 -1
        let edge = rotate_shape(&Shape::Rect { a: (10, 10), b: (40, 30), stroke: 1 }, 40, 30);
        assert_eq!(shape_bounds(&edge), (0, 10, 20, 40));
        // 聚光灯同样是闭合区域
        let spot = rotate_shape(&Shape::Spotlight { a: (10, 10), b: (40, 30) }, 40, 30);
        assert_eq!(shape_bounds(&spot), (0, 10, 20, 40));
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
