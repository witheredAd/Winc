//! Typst 所见即所得预览的 CPUI 绘制：居中纸张卡片、物理像素对齐位图、选区、IME 组字、
//! 单光标，以及光标进入数学公式 / 代码块 / `#` 指令时的就地无焦点源码透视镜。

use cpui_render::{Color, Font, Frame, Rect};
use tylina_bridge::{SourceLensKind, SourceLensSpan};
use winc_i18n::t;

use crate::app::preview::typst::LensLayout;
use crate::app::{App, Focus};
use crate::view::{draw_card, ellipsize, mono_label, ui_text_small};
use winc_theme::{Palette, RADIUS_POPUP};

/// 源码透视镜最多同时显示的可见行数（超出时自动跟随光标纵向滚动）。
const MAX_LENS_LINES: usize = 10;

/// 纸张占位底色：深色主题贴合编辑器底色，浅色主题保持纸张纯白。
fn page_bg(p: &Palette) -> Color {
    if p.dark {
        p.editor_bg
    } else {
        Color::hex(0xffffff)
    }
}

/// 绘制 1px 细边框（不覆盖内部像素）。
fn draw_thin_outline(frame: &mut Frame<'_>, rect: Rect, color: Color, clip: Rect) {
    let t = 1.0;
    frame.rect_clipped(Rect::new(rect.x, rect.y, rect.w, t), 0.0, color, clip);
    frame.rect_clipped(
        Rect::new(rect.x, rect.bottom() - t, rect.w, t),
        0.0,
        color,
        clip,
    );
    frame.rect_clipped(Rect::new(rect.x, rect.y, t, rect.h), 0.0, color, clip);
    frame.rect_clipped(
        Rect::new(rect.right() - t, rect.y, t, rect.h),
        0.0,
        color,
        clip,
    );
}

/// 在 `area`（窗口坐标）内绘制当前标签的 Typst 渲染视图，并同步系统输入法候选窗位置。
pub(in crate::view) fn draw(app: &mut App, frame: &mut Frame<'_>, area: Rect) {
    let p = &*app.palette;
    frame.surface(area, p.editor_bg);
    app.preview.typst.area = area;
    if area.w <= 0.0 || area.h <= 0.0 {
        app.preview.typst.lens_layout = None;
        return;
    }

    let (border, bg, sel_color, caret_color, accent, error_color, popup_bg) = (
        p.border,
        page_bg(p),
        // `p.selection` 是给代码编辑区垫在字底的不透明底色；Typst 选区画在页面位图上方，必须半透明才不会盖住文字。
        p.accent.alpha(if p.dark { 0.30 } else { 0.22 }),
        p.caret,
        p.accent,
        p.error,
        p.popup_bg,
    );
    app.preview
        .typst
        .sync_dark_theme(p.dark.then_some((p.editor_bg, p.text)));

    let scale = frame.scale();
    app.preview.typst.lay_out(area.w);
    app.sync_typst(scale);

    let snap = |v: f32| (v * scale).round() / scale;
    let px = |v: f32| (v * scale).round().max(1.0) as u32;

    let scroll = app.preview.typst.scroll;
    let scroll_x = app.preview.typst.scroll_x;
    let pt_scale = app.preview.typst.scale_px_per_pt.max(0.01);
    let page_count = app.preview.typst.page_rects.len();
    let lens_active = app.typst_live() && app.preview.typst.lens.is_some();

    for i in 0..page_count {
        let r = app.preview.typst.page_rects[i];
        let top = area.y + r.y - scroll;
        if top + r.h < area.y || top > area.bottom() {
            continue;
        }
        let (dw, dh) = (px(r.w), px(r.h));
        let page = Rect::new(
            snap(area.x + r.x - scroll_x),
            snap(top),
            dw as f32 / scale,
            dh as f32 / scale,
        );
        frame.rect_clipped(page.inset(-1.0, -1.0), 0.0, border, area);
        frame.rect_clipped(page, 0.0, bg, area);

        if let Some(rendered) = app.preview.typst.rendered.get(&i) {
            if (rendered.width, rendered.height) == (dw, dh) {
                frame.pixels((page.x, page.y), dw, dh, &rendered.rgba, area);
            } else {
                frame.pixels_scaled(page, rendered.width, rendered.height, &rendered.rgba, area);
            }
        }

        // 当前正在透视编辑的公式/代码块：在渲染页上标出柔和的强调色底纹与细框，明确视觉锚点。
        if lens_active {
            let lens_tint = accent.alpha(0.08);
            let lens_outline = accent.alpha(0.55);
            for bx in &app.preview.typst.lens_boxes {
                if bx.page_index != i {
                    continue;
                }
                let rect = Rect::new(
                    snap(page.x + bx.x_pt * pt_scale - 3.0),
                    snap(page.y + bx.y_pt * pt_scale - 2.0),
                    (bx.width_pt * pt_scale).max(8.0) + 6.0,
                    (bx.height_pt * pt_scale).max(12.0) + 4.0,
                );
                frame.rect_clipped(rect, 3.0, lens_tint, area);
                draw_thin_outline(frame, rect, lens_outline, area);
            }
        }

        // 选区高亮框。
        for bx in &app.preview.typst.selection_boxes {
            if bx.page_index != i {
                continue;
            }
            let rect = Rect::new(
                page.x + bx.x_pt * pt_scale,
                page.y + bx.y_pt * pt_scale,
                (bx.width_pt * pt_scale).max(2.0),
                (bx.height_pt * pt_scale).max(2.0),
            );
            frame.rect_clipped(rect, 2.0, sel_color, area);
        }

        // IME 组字预编辑下划线（透视镜打开时改在透视镜内联呈现）。
        if !lens_active {
            let preedit_fill = accent.alpha(0.14);
            for bx in &app.preview.typst.preedit_boxes {
                if bx.page_index != i {
                    continue;
                }
                let x = page.x + bx.x_pt * pt_scale;
                let y = page.y + bx.y_pt * pt_scale;
                let w = (bx.width_pt * pt_scale).max(4.0);
                let h = (bx.height_pt * pt_scale).max(4.0);
                frame.rect_clipped(Rect::new(x, y, w, h), 1.5, preedit_fill, area);
                frame.rect_clipped(Rect::new(x, y + h - 1.5, w, 1.5), 0.0, accent, area);
            }
        }

        // 主光标（透视镜打开时隐藏页面重复光标，严格保持全局单光标、零焦点困惑）。
        if !lens_active
            && let Some(c) = app.preview.typst.caret
            && c.page_index == i
        {
            let focused = app.window.focused && app.focus == Focus::Editor;
            let blink_on = !focused
                || (app.preview.typst.blink_epoch.elapsed().as_millis() / 530).is_multiple_of(2);
            if blink_on {
                let raw_h = c.height_pt * pt_scale;
                let h = raw_h.max(12.0);
                let caret_rect = Rect::new(
                    snap(page.x + c.x_pt * pt_scale),
                    snap(page.y + c.y_pt * pt_scale - (h - raw_h) * 0.5),
                    2.0,
                    h,
                );
                let col = if focused {
                    caret_color
                } else {
                    caret_color.alpha(0.45)
                };
                frame.rect_clipped(caret_rect, 1.0, col, area);
            }
        }
    }

    // 绘制就地无焦点源码透视镜（紧贴公式/代码块正下方，单光标同步编辑，移出即消）。
    if let Some(span) = app.preview.typst.lens
        && app.typst_live()
    {
        draw_source_lens(app, frame, area, span);
    } else {
        app.preview.typst.lens_layout = None;
    }

    // 同步系统 IME 候选窗到当前活动光标（优先透视镜光标，否则页面光标）。
    if app.typst_live() {
        let lens_caret = app
            .preview
            .typst
            .lens_layout
            .as_ref()
            .and_then(|l| l.caret_rect);
        if let Some(caret_rect) = lens_caret {
            app.ime.cursor = Some(caret_rect);
        } else if let Some(caret_rect) = app.preview.typst.caret_window_rect() {
            app.ime.cursor = Some(caret_rect);
        }
    }

    // 非阻塞底部编译诊断条（保留上一帧渲染结果）。
    if let Some(msg) = app.preview.typst.diagnostic.clone() {
        let first = msg.lines().next().unwrap_or(msg.as_str());
        let bar = Rect::new(
            area.x + 14.0,
            (area.bottom() - 32.0).max(area.y + 8.0),
            (area.w - 28.0).max(40.0),
            24.0,
        );
        frame.rect_clipped(bar.inset(-1.0, -1.0), RADIUS_POPUP, error_color, area);
        frame.rect_clipped(bar, RADIUS_POPUP, popup_bg, area);
        let text = ellipsize(frame, first, app.fonts.ui_small, (bar.w - 20.0).max(16.0));
        ui_text_small(frame, app, bar.x + 10.0, bar, &text, error_color, bar);
    }
}

/// 一行待绘制的源码透视镜文本。
struct LensLine {
    /// 行起点在原文档中的 UTF-8 字节偏移（不含瞬态 IME preedit）。
    doc_start: usize,
    /// 行终点在原文档中的 UTF-8 字节偏移（不含行尾 `\n` 与瞬态 preedit）。
    doc_end: usize,
    /// 可见绘制文本（如光标位于本行且正在 IME 组字，已拼接瞬态 preedit）。
    display: String,
    /// 本行内 IME 预编辑文本的字节区间（相对 `display`）。
    preedit_in_display: Option<(usize, usize)>,
    /// 本行内光标在 `display` 中的字节偏移（仅光标所在行为 `Some`）。
    caret_in_display: Option<usize>,
    /// 逐字符起点 `(文档字节偏移, 相对行首像素 x)`（含行末哨兵）。
    stops: Vec<(usize, f32)>,
    /// 本行绘制总宽（逻辑像素）。
    width: f32,
}

/// 绘制紧贴当前数学公式 / 代码块下方的无焦点源码透视镜卡片。
fn draw_source_lens(app: &mut App, frame: &mut Frame<'_>, area: Rect, span: SourceLensSpan) {
    let Some((raw_span, span_start, sel_from, sel_to, head_b)) =
        app.editor.active().and_then(|doc| {
            let rope = doc.text().rope()?;
            let len_b = rope.len_bytes();
            let s = span.range.0.min(len_b);
            let e = span.range.1.min(len_b).max(s);
            let chars = rope.len_chars();
            let from = rope.char_to_byte(doc.selection.from().min(chars));
            let to = rope.char_to_byte(doc.selection.to().min(chars));
            let head = rope.char_to_byte(doc.selection.head.min(chars));
            Some((rope.byte_slice(s..e).to_string(), s, from, to, head))
        })
    else {
        app.preview.typst.lens_layout = None;
        return;
    };

    let preedit = app.preedit_at(Focus::Editor).to_owned();
    let preedit_cursor = app.preedit_cursor(&preedit).unwrap_or(preedit.len());
    let code_size = (app.fonts.code - 0.5).max(12.0);
    let mono_font = Font::mono(code_size);
    let line_h = (code_size * 1.55).round().max(19.0);

    // 拆分源文本为行，拼接当前行内的瞬态 IME preedit，并量取逐字符像素停靠点。
    let mut lines: Vec<LensLine> = Vec::new();
    let mut caret_line_idx = 0usize;
    let mut caret_x_in_line = 0.0_f32;
    let mut max_line_w = 0.0_f32;

    let mut rel_offset = 0usize;
    for raw_line in raw_span.split('\n') {
        let doc_start = span_start + rel_offset;
        let doc_end = doc_start + raw_line.len();
        rel_offset += raw_line.len() + 1;

        let line_idx = lines.len();
        let has_caret = head_b >= doc_start && head_b <= doc_end;

        let (display, preedit_in_display, caret_in_display) = if has_caret {
            caret_line_idx = line_idx;
            let local_caret = (head_b - doc_start).min(raw_line.len());
            if !preedit.is_empty() {
                let mut s = String::with_capacity(raw_line.len() + preedit.len());
                s.push_str(&raw_line[..local_caret]);
                let p_start = s.len();
                s.push_str(&preedit);
                let p_end = s.len();
                s.push_str(&raw_line[local_caret..]);
                let c_disp = p_start + preedit_cursor.min(preedit.len());
                (s, Some((p_start, p_end)), Some(c_disp))
            } else {
                (raw_line.to_owned(), None, Some(local_caret))
            }
        } else {
            (raw_line.to_owned(), None, None)
        };

        // 逐字符量取原文档字符对应的像素位置（供 0ms 点击与选区对齐）。
        let mut stops = Vec::with_capacity(raw_line.chars().count() + 1);
        for (byte_i, _) in raw_line.char_indices() {
            let x = frame.measure(mono_font, &raw_line[..byte_i]);
            stops.push((doc_start + byte_i, x));
        }
        let raw_w = frame.measure(mono_font, raw_line);
        stops.push((doc_end, raw_w));

        let display_w = if preedit_in_display.is_some() {
            frame.measure(mono_font, &display)
        } else {
            raw_w
        };
        if let Some(c_disp) = caret_in_display {
            caret_x_in_line = frame.measure(mono_font, &display[..c_disp.min(display.len())]);
        }
        max_line_w = max_line_w.max(display_w);

        lines.push(LensLine {
            doc_start,
            doc_end,
            display,
            preedit_in_display,
            caret_in_display,
            stops,
            width: display_w,
        });
    }
    if lines.is_empty() {
        app.preview.typst.lens_layout = None;
        return;
    }

    let multiline = lines.len() > 1;
    let visible_lines = lines.len().min(MAX_LENS_LINES);
    let badge_text = span.kind.label();
    let badge_w = frame.measure(Font::ui(app.fonts.ui_small), badge_text) + 12.0;

    let pad_x = 10.0;
    let pad_y = 6.0;
    let header_h = if multiline { 20.0 } else { 0.0 };
    let inline_badge_gap = if multiline { 0.0 } else { badge_w + 8.0 };

    let max_card_w = (area.w - 28.0).clamp(140.0, if multiline { 660.0 } else { 600.0 });
    let min_card_w = if multiline { 240.0 } else { 120.0 };
    let card_w = (pad_x * 2.0 + inline_badge_gap + max_line_w + 14.0).clamp(min_card_w, max_card_w);
    let card_h = header_h + pad_y * 2.0 + visible_lines as f32 * line_h;

    // 锚定在渲染公式/代码块正下方 6px；底部放不下时自动翻到正上方 6px。
    let (card_x, card_y) = if let Some(anchor) = app.preview.typst.lens_anchor_window_rect() {
        let x = anchor.x.clamp(
            area.x + 12.0,
            (area.right() - card_w - 12.0).max(area.x + 12.0),
        );
        let below = anchor.bottom() + 6.0;
        let y = if below + card_h <= area.bottom() - 10.0 {
            below
        } else {
            (anchor.y - 6.0 - card_h).max(area.y + 8.0)
        };
        (x.round(), y.round())
    } else {
        // 不可见指令（如 `#let` / `#set`）：居中悬停在编辑区顶部。
        let x = (area.x + (area.w - card_w) * 0.5).max(area.x + 12.0);
        let y = area.y + 12.0;
        (x.round(), y.round())
    };

    let card = Rect::new(card_x, card_y, card_w.round(), card_h.round());
    let text_area = Rect::new(
        card.x + pad_x + inline_badge_gap,
        card.y + header_h + pad_y,
        (card.w - pad_x * 2.0 - inline_badge_gap).max(20.0),
        visible_lines as f32 * line_h,
    );

    // 水平/竖直自动跟随光标，确保长公式或长代码块始终可见光标所在区域。
    let scroll_x = if caret_x_in_line > text_area.w - 12.0 {
        (caret_x_in_line - text_area.w + 24.0).max(0.0)
    } else {
        0.0
    };
    let scroll_y = if lines.len() > MAX_LENS_LINES {
        let caret_top = caret_line_idx as f32 * line_h;
        let max_scroll_y = (lines.len() - MAX_LENS_LINES) as f32 * line_h;
        if caret_top + line_h > text_area.h {
            (caret_top + line_h - text_area.h).clamp(0.0, max_scroll_y)
        } else {
            0.0
        }
    } else {
        0.0
    };

    // 卡片底板与柔和强调色描边（与上方公式高亮框呼应）。
    let (popup_bg, accent, text_color, text_muted, text_dim, sel_color, caret_color, border) = {
        let p = &*app.palette;
        (
            p.popup_bg,
            p.accent,
            p.text,
            p.text_muted,
            p.text_dim,
            p.selection,
            p.caret,
            p.border,
        )
    };
    {
        let p = &*app.palette;
        draw_card(frame, p, card, RADIUS_POPUP, popup_bg);
    }
    draw_thin_outline(frame, card, accent.alpha(0.40), area);

    // 徽标（单行放左侧紧凑胶囊；多行放顶部轻栏 + Esc 提示）。
    let badge_bg = accent.alpha(0.12);
    if multiline {
        let header = Rect::new(
            card.x + pad_x,
            card.y + 2.0,
            card.w - pad_x * 2.0,
            header_h - 2.0,
        );
        ui_text_small(frame, app, header.x, header, badge_text, accent, card);
        let hint = t!("preview-typst-lens-exit");
        let hint_w = frame.measure(Font::ui(app.fonts.ui_small), hint);
        if header.w > badge_w + hint_w + 16.0 {
            ui_text_small(
                frame,
                app,
                header.right() - hint_w,
                header,
                hint,
                text_dim,
                card,
            );
        }
        frame.rect_clipped(
            Rect::new(card.x + 1.0, card.y + header_h, card.w - 2.0, 1.0),
            0.0,
            border,
            card,
        );
    } else {
        let pill = Rect::new(
            card.x + pad_x,
            (card.y + (card.h - 18.0) * 0.5).round(),
            badge_w,
            18.0,
        );
        frame.rect_clipped(pill, 4.0, badge_bg, card);
        ui_text_small(frame, app, pill.x + 6.0, pill, badge_text, accent, pill);
    }

    // 绘制各行选区、IME 预编辑、等宽源码文本和唯一闪烁光标。
    let scale = frame.scale();
    let snap = |v: f32| (v * scale).round() / scale;
    let focused = app.window.focused && app.focus == Focus::Editor;
    let blink_on =
        !focused || (app.preview.typst.blink_epoch.elapsed().as_millis() / 530).is_multiple_of(2);
    let mut caret_rect: Option<Rect> = None;
    let total_lines = lines.len();

    for (idx, line) in lines.iter().enumerate() {
        let row_y = text_area.y + idx as f32 * line_h - scroll_y;
        if row_y + line_h < text_area.y || row_y > text_area.bottom() {
            continue;
        }
        let row = Rect::new(text_area.x, row_y, text_area.w, line_h);
        let draw_x = text_area.x - scroll_x;

        // 选区高亮（当选区与本行相交时）。
        if sel_from < sel_to
            && sel_to > line.doc_start
            && sel_from < line.doc_end.max(line.doc_start + 1)
        {
            let s_b = sel_from.clamp(line.doc_start, line.doc_end);
            let e_b = sel_to.clamp(line.doc_start, line.doc_end);
            if s_b < e_b || (sel_to > line.doc_end && sel_from <= line.doc_end) {
                let x0 = lookup_stop_x(&line.stops, s_b);
                let x1 = if sel_to > line.doc_end {
                    line.width + 6.0
                } else {
                    lookup_stop_x(&line.stops, e_b)
                };
                let sel_rect =
                    Rect::new(draw_x + x0, row_y + 1.0, (x1 - x0).max(3.0), line_h - 2.0);
                frame.rect_clipped(sel_rect, 2.0, sel_color, text_area);
            }
        }

        // IME 组字预编辑底纹与下划线。
        if let Some((ps, pe)) = line.preedit_in_display {
            let x0 = frame.measure(mono_font, &line.display[..ps]);
            let x1 = frame.measure(mono_font, &line.display[..pe]);
            let pre_w = (x1 - x0).max(4.0);
            frame.rect_clipped(
                Rect::new(draw_x + x0, row_y + 1.0, pre_w, line_h - 2.0),
                2.0,
                accent.alpha(0.14),
                text_area,
            );
            frame.rect_clipped(
                Rect::new(draw_x + x0, row_y + line_h - 2.5, pre_w, 1.5),
                0.0,
                accent,
                text_area,
            );
        }

        // 源码文本：将外层定界符（`$` / `` ` `` / ```` ```lang ````）轻微弱化，主体更清晰。
        draw_lens_line_text(
            frame,
            app,
            code_size,
            draw_x,
            row,
            &line.display,
            span,
            idx,
            total_lines,
            text_color,
            text_muted,
            text_area,
        );

        // 唯一闪烁光标。
        if let Some(c_disp) = line.caret_in_display {
            let cx =
                draw_x + frame.measure(mono_font, &line.display[..c_disp.min(line.display.len())]);
            let cr = Rect::new(snap(cx), snap(row_y + 2.0), 2.0, (line_h - 4.0).max(12.0));
            caret_rect = Some(cr);
            if blink_on {
                let col = if focused {
                    caret_color
                } else {
                    caret_color.alpha(0.45)
                };
                frame.rect_clipped(cr, 1.0, col, text_area);
            }
        }
    }

    app.preview.typst.lens_layout = Some(LensLayout {
        card,
        text_area,
        line_height: line_h,
        scroll_x,
        scroll_y,
        line_stops: lines.into_iter().map(|l| l.stops).collect(),
        caret_rect,
    });
}

/// 在透视镜内绘制单行等宽源码：淡化外层定界符（`$`、`` ` ``、围栏行），突出真实公式/代码内容。
#[allow(clippy::too_many_arguments)]
fn draw_lens_line_text(
    frame: &mut Frame<'_>,
    app: &App,
    code_size: f32,
    x: f32,
    row: Rect,
    text: &str,
    span: SourceLensSpan,
    line_idx: usize,
    total_lines: usize,
    text_color: Color,
    delim_color: Color,
    clip: Rect,
) {
    if text.is_empty() {
        return;
    }
    match span.kind {
        SourceLensKind::InlineMath | SourceLensKind::BlockMath => {
            let lead = (line_idx == 0 && text.starts_with('$')).then_some(1usize);
            let trail = (span.closed
                && line_idx + 1 == total_lines
                && text.ends_with('$')
                && text.len() > lead.unwrap_or(0))
            .then_some(1usize);
            draw_delimited_text(
                frame,
                app,
                code_size,
                x,
                row,
                text,
                lead.unwrap_or(0),
                trail.unwrap_or(0),
                text_color,
                delim_color,
                clip,
            );
        }
        SourceLensKind::InlineRaw => {
            let lead = if line_idx == 0 {
                text.bytes().take_while(|&b| b == b'`').count()
            } else {
                0
            };
            let trail = if span.closed && line_idx + 1 == total_lines {
                let t = text.bytes().rev().take_while(|&b| b == b'`').count();
                if lead + t <= text.len() { t } else { 0 }
            } else {
                0
            };
            draw_delimited_text(
                frame,
                app,
                code_size,
                x,
                row,
                text,
                lead,
                trail,
                text_color,
                delim_color,
                clip,
            );
        }
        SourceLensKind::FencedRaw => {
            let is_fence_line = (line_idx == 0 && text.trim_start().starts_with("```"))
                || (span.closed
                    && line_idx + 1 == total_lines
                    && text.trim_start().starts_with("```"));
            let col = if is_fence_line {
                delim_color
            } else {
                text_color
            };
            mono_label(frame, app, code_size, (x, row), text, col, clip);
        }
        SourceLensKind::Directive => {
            mono_label(frame, app, code_size, (x, row), text, text_color, clip);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_delimited_text(
    frame: &mut Frame<'_>,
    app: &App,
    code_size: f32,
    mut x: f32,
    row: Rect,
    text: &str,
    lead: usize,
    trail: usize,
    text_color: Color,
    delim_color: Color,
    clip: Rect,
) {
    let mid_end = text.len().saturating_sub(trail);
    if lead > 0 && lead <= text.len() {
        x = mono_label(
            frame,
            app,
            code_size,
            (x, row),
            &text[..lead],
            delim_color,
            clip,
        );
    }
    if lead < mid_end {
        x = mono_label(
            frame,
            app,
            code_size,
            (x, row),
            &text[lead..mid_end],
            text_color,
            clip,
        );
    }
    if trail > 0 && mid_end < text.len() {
        mono_label(
            frame,
            app,
            code_size,
            (x, row),
            &text[mid_end..],
            delim_color,
            clip,
        );
    }
}

fn lookup_stop_x(stops: &[(usize, f32)], byte_off: usize) -> f32 {
    match stops.binary_search_by_key(&byte_off, |&(off, _)| off) {
        Ok(i) => stops[i].1,
        Err(i) => stops
            .get(i)
            .or_else(|| stops.last())
            .map_or(0.0, |&(_, x)| x),
    }
}
