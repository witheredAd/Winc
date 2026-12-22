//! 原生 Typst 所见即所得预览与实时编辑（基于共享的 [`tylina_bridge`]）。
//!
//! 在 `PreviewMode::Preview` 下支持直接点击定位、拖选、中文输入法组字与提交、视觉上下行移动、
//! 快捷格式化（⌘B / ⌘I / ⇧⌘X）和滚轮/快捷键缩放；在 `PreviewMode::Split` 下与左侧源码双向联动。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// 为 Typst sidecar 解析工作区根目录：
/// 1. 优先采用配置项 `typst.root`（`.winc/config.json` 优先于用户配置；相对路径相对项目根或当前文件目录）；
/// 2. 否则采用包含该文件的已打开工作区根；
/// 3. 否则向上查找标准 Typst 项目标记 `typst.toml`。
pub(in crate::app) fn resolve_typst_root(
    file_path: &Path,
    project_root: Option<&Path>,
    configured_root: Option<&str>,
) -> Option<PathBuf> {
    if let Some(raw) = configured_root.map(str::trim).filter(|s| !s.is_empty()) {
        let p = Path::new(raw);
        let resolved = if p.is_absolute() {
            p.to_path_buf()
        } else if let Some(base) = project_root.or_else(|| file_path.parent()) {
            base.join(p)
        } else {
            p.to_path_buf()
        };
        return Some(std::fs::canonicalize(&resolved).unwrap_or(resolved));
    }
    if let Some(root) = project_root
        && file_path.starts_with(root)
    {
        return Some(root.to_path_buf());
    }
    let mut cur = file_path.parent()?;
    loop {
        if cur.join("typst.toml").is_file() {
            return Some(cur.to_path_buf());
        }
        match cur.parent() {
            Some(parent) => cur = parent,
            None => return None,
        }
    }
}

use cpui_render::{Color, Rect};
use tylina_bridge::{
    CaretPosition, EngineCmd, EngineEvent, NavDirection, NavGranularity, PT_PER_INCH, PageMetrics,
    PixelFormat, SelectionBox, SourceEdit, SourceLensSpan, TypstCommand, TypstEngine,
    WorkspaceSnapshot, find_source_lens, smart_newline, spawn_default, splice_preedit,
};
use winc_core::{Selection, movement};
use winc_editor::{Command, DocumentId, PreviewKind, PreviewMode};
use winit::keyboard::{Key, NamedKey};

use crate::app::{App, Drag, Focus, UserEvent};

/// 页面列四周留白（逻辑像素）。
pub(crate) const PAD: f32 = 28.0;
/// 相邻页间距（逻辑像素）。
pub(crate) const GAP: f32 = 16.0;
/// 缩放为 1 时的最大显示宽度（逻辑像素）。
pub(crate) const MAX_PAGE_WIDTH: f32 = 860.0;
/// 最小/最大缩放倍数。
const ZOOM_RANGE: (f32, f32) = (0.5, 2.5);
/// 方向键翻页滚动步长（逻辑像素）。
const ARROW_STEP: f32 = 48.0;

/// 已解码的一页 Typst 位图（直通道 RGBA8，可选深色主题重着色）。
pub(crate) struct RenderedPage {
    /// 像素宽。
    pub(crate) width: u32,
    /// 像素高。
    pub(crate) height: u32,
    /// 直通道 RGBA8 像素（适合 `cpui-render` 直接绘制）。
    pub(crate) rgba: Vec<u8>,
    /// 原始浅色像素缓存（切换主题时无需重新向 sidecar 请求渲染）。
    raw_rgba: Vec<u8>,
    /// 当前 `rgba` 对应的深色主题 `(bg, fg)`；浅色主题为 `None`。
    dark: Option<([u8; 3], [u8; 3])>,
    /// 生成该页的编译序号。
    pub(crate) generation: u64,
    /// 光栅化时的 PPI。
    pub(crate) ppi: f64,
}

impl RenderedPage {
    fn from_straight_rgba(
        width: u32,
        height: u32,
        raw_rgba: Vec<u8>,
        generation: u64,
        ppi: f64,
        dark: Option<([u8; 3], [u8; 3])>,
    ) -> Self {
        let mut rgba = raw_rgba.clone();
        if let Some((bg, fg)) = dark {
            recolor_dark_in_place(&mut rgba, bg, fg);
        }
        Self {
            width,
            height,
            rgba,
            raw_rgba,
            dark,
            generation,
            ppi,
        }
    }

    fn sync_dark(&mut self, dark: Option<([u8; 3], [u8; 3])>) {
        if self.dark == dark {
            return;
        }
        self.rgba.clone_from(&self.raw_rgba);
        if let Some((bg, fg)) = dark {
            recolor_dark_in_place(&mut self.rgba, bg, fg);
        }
        self.dark = dark;
    }
}

/// 按保持色相的亮度反转把白纸黑字的 Typst 页面贴合到深色主题的 `bg..fg`。
fn recolor_dark_in_place(rgba: &mut [u8], bg: [u8; 3], fg: [u8; 3]) {
    let map = |c: i32, lo: u8, hi: u8| -> u8 {
        let (lo, hi) = (i32::from(lo), i32::from(hi));
        (lo + ((hi - lo) * c + 127) / 255).clamp(0, 255) as u8
    };
    for px in rgba.as_chunks_mut::<4>().0 {
        let (r, g, b) = (i32::from(px[0]), i32::from(px[1]), i32::from(px[2]));
        let hi = r.max(g).max(b);
        let lo = r.min(g).min(b);
        let delta = 255 - hi - lo;
        px[0] = map(r + delta, bg[0], fg[0]);
        px[1] = map(g + delta, bg[1], fg[1]);
        px[2] = map(b + delta, bg[2], fg[2]);
    }
}

pub(crate) fn theme_rgb(color: Color) -> [u8; 3] {
    let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    [ch(color.r), ch(color.g), ch(color.b)]
}

/// 上一帧绘制的就地源码透视镜几何信息，用于 0ms 鼠标点击/拖选与 IME 候选窗定位。
#[derive(Clone, Debug)]
pub(crate) struct LensLayout {
    /// 卡片外框（窗口坐标）。
    pub(crate) card: Rect,
    /// 等宽源码绘制区（窗口坐标）。
    pub(crate) text_area: Rect,
    /// 单行高度（逻辑像素）。
    pub(crate) line_height: f32,
    /// 水平滚动偏移（逻辑像素）。
    pub(crate) scroll_x: f32,
    /// 竖直滚动偏移（逻辑像素）。
    pub(crate) scroll_y: f32,
    /// 每行内每个字符（含行末）对应的 `(文档 UTF-8 字节偏移, 相对 text_area.x 的逻辑像素 x)`。
    pub(crate) line_stops: Vec<Vec<(usize, f32)>>,
    /// 透视镜内光标的窗口矩形。
    pub(crate) caret_rect: Option<Rect>,
}

impl LensLayout {
    /// 把窗口坐标 `(x, y)` 映射为透视镜内最近的文档 UTF-8 字节偏移。
    pub(crate) fn hit_byte(&self, x: f32, y: f32) -> Option<usize> {
        if self.line_stops.is_empty() || self.line_height <= 0.0 {
            return None;
        }
        let rel_y = y - self.text_area.y + self.scroll_y;
        let line_idx = if rel_y <= 0.0 {
            0
        } else {
            ((rel_y / self.line_height) as usize).min(self.line_stops.len() - 1)
        };
        let stops = &self.line_stops[line_idx];
        if stops.is_empty() {
            return None;
        }
        let rel_x = x - self.text_area.x + self.scroll_x;
        let mut best_off = stops[0].0;
        let mut best_dist = (rel_x - stops[0].1).abs();
        for &(off, sx) in &stops[1..] {
            let d = (rel_x - sx).abs();
            if d < best_dist {
                best_dist = d;
                best_off = off;
            }
        }
        Some(best_off)
    }
}

/// Typst 编译快照及当前光标、选区、IME 预编辑范围。
struct TypstSnapshot {
    workspace: WorkspaceSnapshot,
    caret: usize,
    selection: Option<(usize, usize)>,
    preedit: Option<(usize, usize)>,
}

/// 单个窗格的 Typst 预览与所见即所得状态。
pub(crate) struct TypstPreview {
    /// 上一帧绘制的区域（窗口坐标，用于鼠标命中与滚轮判断）。
    pub(crate) area: Rect,
    /// 后台 Typst 引擎（首次打开 `.typ` 时按需启动）。
    engine: Option<Box<dyn TypstEngine>>,
    /// 各页的逻辑尺寸（Typst pt）。
    pub(crate) pages: Vec<PageMetrics>,
    /// 已渲染好的各页位图。
    pub(crate) rendered: HashMap<usize, RenderedPage>,
    /// 竖直滚动偏移（逻辑像素）。
    pub(crate) scroll: f32,
    /// 水平滚动偏移（逻辑像素）。
    pub(crate) scroll_x: f32,
    /// 缩放倍数（1.0 为适应宽度）。
    pub(crate) zoom: f32,
    /// 排版后内容总宽高（逻辑像素）。
    pub(crate) content_width: f32,
    /// 排版后内容总高度（逻辑像素）。
    pub(crate) content_height: f32,
    /// 当前缩放下每 Typst pt 对应的逻辑像素。
    pub(crate) scale_px_per_pt: f32,
    /// 上次排布的各页矩形（相对内容左上角，逻辑像素）。
    pub(crate) page_rects: Vec<Rect>,
    /// 当前光标在渲染页面上的位置（Typst pt）。
    pub(crate) caret: Option<CaretPosition>,
    /// 选区高亮框（Typst pt）。
    pub(crate) selection_boxes: Vec<SelectionBox>,
    /// IME 组字预编辑下划线框（Typst pt）。
    pub(crate) preedit_boxes: Vec<SelectionBox>,
    /// 当前光标所在的数学公式 / 代码块 / `#` 指令源码区间（0ms 纯本地扫描）。
    pub(crate) lens: Option<SourceLensSpan>,
    /// 当前源码透视镜在渲染页上对应的包围框（Typst pt）。
    pub(crate) lens_boxes: Vec<SelectionBox>,
    /// 最近一次有效的透视镜锚点框（在未闭合公式等临时语法错期间保底防闪烁）。
    pub(crate) last_lens_anchor: Option<SelectionBox>,
    /// 上一帧绘制的透视镜卡片布局（用于点击/拖选与滚动延续）。
    pub(crate) lens_layout: Option<LensLayout>,
    /// 当前拖拽是否起始于源码透视镜内部。
    lens_dragging: bool,
    /// 连续上下移动时保持的水平坐标（Typst pt）。
    preferred_x: Option<f64>,
    /// 最近一次待回包的视觉导航方向（若 sidecar 跨块返回 `None`，自动回退到源行上下移）。
    pending_nav: Option<NavDirection>,
    /// 最近一次编译对应的文档、版本号、选区与组字文本。
    doc_id: Option<DocumentId>,
    revision: u64,
    seen_selection: Option<Selection>,
    seen_preedit: String,
    seen_preedit_cursor: Option<usize>,
    /// 单调递增的编译序号、光标查询序号与交互序号。
    /// `compile_gen` 仅在文档内容变化时递增，避免移动光标作废在途编译结果或重复光栅化页面。
    compile_gen: u64,
    caret_gen: u64,
    seq: u64,
    source_revision: usize,
    /// 最近一次快照（供滚动/缩放补渲染未缓存页使用）。
    last_snapshot: Option<WorkspaceSnapshot>,
    /// 最近一次编译诊断消息（非致命：保留上一帧渲染结果）。
    pub(crate) diagnostic: Option<String>,
    /// 光标闪烁重置时刻。
    pub(crate) blink_epoch: Instant,
    /// 当前深色主题色值缓存。
    dark: Option<([u8; 3], [u8; 3])>,
    /// 下次光标到达时是否滚入视野。
    scroll_to_caret: bool,
}

impl Default for TypstPreview {
    fn default() -> Self {
        Self {
            area: Rect::default(),
            engine: None,
            pages: Vec::new(),
            rendered: HashMap::new(),
            scroll: 0.0,
            scroll_x: 0.0,
            zoom: 1.0,
            content_width: 0.0,
            content_height: 0.0,
            scale_px_per_pt: 96.0 / PT_PER_INCH,
            page_rects: Vec::new(),
            caret: None,
            selection_boxes: Vec::new(),
            preedit_boxes: Vec::new(),
            lens: None,
            lens_boxes: Vec::new(),
            last_lens_anchor: None,
            lens_layout: None,
            lens_dragging: false,
            preferred_x: None,
            pending_nav: None,
            doc_id: None,
            revision: 0,
            seen_selection: None,
            seen_preedit: String::new(),
            seen_preedit_cursor: None,
            compile_gen: 0,
            caret_gen: 0,
            seq: 0,
            source_revision: 0,
            last_snapshot: None,
            diagnostic: None,
            blink_epoch: Instant::now(),
            dark: None,
            scroll_to_caret: false,
        }
    }
}

impl TypstPreview {
    /// 是否持有可释放的页面位图缓存。
    pub(crate) fn has_reclaimable_bitmaps(&self) -> bool {
        !self.rendered.is_empty()
    }

    /// 释放后台缓存的页面位图，保留排版与滚动位置。
    pub(crate) fn release_bitmaps(&mut self) {
        self.rendered.clear();
    }

    /// 同步深色主题重着色参数。
    pub(crate) fn sync_dark_theme(&mut self, dark: Option<(Color, Color)>) {
        let next = dark.map(|(bg, fg)| (theme_rgb(bg), theme_rgb(fg)));
        if self.dark == next {
            return;
        }
        self.dark = next;
        for page in self.rendered.values_mut() {
            page.sync_dark(next);
        }
    }

    /// 按视口宽度 `width` 计算各页在内容中的位置（逻辑像素）。
    pub(crate) fn lay_out(&mut self, width: f32) {
        if self.pages.is_empty() || width <= 1.0 {
            self.page_rects.clear();
            self.content_width = width.max(0.0);
            self.content_height = 0.0;
            return;
        }
        let widest = self
            .pages
            .iter()
            .map(|p| p.width_pt)
            .fold(0.0_f32, f32::max)
            .max(1.0);
        let shown = (width - PAD * 2.0).clamp(1.0, MAX_PAGE_WIDTH) * self.zoom;
        let content_w = width.max(shown + PAD * 2.0);
        let scale = shown / widest;
        let mut y = PAD;
        let mut rects = Vec::with_capacity(self.pages.len());
        for p in &self.pages {
            let w = p.width_pt * scale;
            let h = p.height_pt * scale;
            rects.push(Rect::new((content_w - w) * 0.5, y, w, h));
            y += h + GAP;
        }
        self.scale_px_per_pt = scale;
        self.content_width = content_w;
        self.content_height = (y - GAP + PAD).max(0.0);
        self.page_rects = rects;
        self.clamp_scroll();
    }

    /// 夹紧滚动位置在有效范围内。
    pub(crate) fn clamp_scroll(&mut self) {
        let max_y = (self.content_height - self.area.h).max(0.0);
        let max_x = (self.content_width - self.area.w).max(0.0);
        self.scroll = self.scroll.clamp(0.0, max_y);
        self.scroll_x = self.scroll_x.clamp(0.0, max_x);
    }

    /// 根据当前视口返回需要优先光栅化的页码。
    pub(crate) fn visible_pages(&self) -> Vec<usize> {
        if self.page_rects.is_empty() {
            return vec![0];
        }
        let vp_h = self.area.h.max(600.0);
        let top = (self.scroll - vp_h * 0.5).max(0.0);
        let bot = self.scroll + vp_h * 1.5;
        let mut out = Vec::new();
        for (i, r) in self.page_rects.iter().enumerate() {
            if r.bottom() >= top && r.y <= bot {
                out.push(i);
            }
        }
        if out.is_empty() {
            out.push(0);
        }
        out
    }

    /// 返回当前缩放与 DPR 下的目标 PPI。
    pub(crate) fn target_ppi(&self, dpr: f32) -> f64 {
        (f64::from(self.scale_px_per_pt) * f64::from(PT_PER_INCH) * f64::from(dpr.clamp(1.0, 3.0)))
            .clamp(96.0, 288.0)
    }

    /// 计算当前光标在窗口坐标系中的矩形（用于绘制与 IME 候选窗定位）。
    pub(crate) fn caret_window_rect(&self) -> Option<Rect> {
        let caret = self.caret?;
        let page = self.page_rects.get(caret.page_index)?;
        let scale = self.scale_px_per_pt.max(0.01);
        let raw_h = caret.height_pt * scale;
        let h = raw_h.max(12.0);
        let x = self.area.x + page.x - self.scroll_x + caret.x_pt * scale;
        let y = self.area.y + page.y - self.scroll + caret.y_pt * scale - (h - raw_h) * 0.5;
        Some(Rect::new(x, y, 2.0, h))
    }

    /// 计算当前透视镜在渲染页上锚定包围框的窗口坐标（优先使用 sidecar 精确框，失败时保底）。
    pub(crate) fn lens_anchor_window_rect(&self) -> Option<Rect> {
        let bx = self
            .lens_boxes
            .iter()
            .copied()
            .reduce(|acc, b| {
                if acc.page_index != b.page_index {
                    return acc;
                }
                let x0 = acc.x_pt.min(b.x_pt);
                let y0 = acc.y_pt.min(b.y_pt);
                let x1 = (acc.x_pt + acc.width_pt).max(b.x_pt + b.width_pt);
                let y1 = (acc.y_pt + acc.height_pt).max(b.y_pt + b.height_pt);
                SelectionBox {
                    page_index: acc.page_index,
                    x_pt: x0,
                    y_pt: y0,
                    width_pt: x1 - x0,
                    height_pt: y1 - y0,
                }
            })
            .or(self.last_lens_anchor);

        if let Some(bx) = bx
            && let Some(page) = self.page_rects.get(bx.page_index)
        {
            let scale = self.scale_px_per_pt.max(0.01);
            return Some(Rect::new(
                self.area.x + page.x - self.scroll_x + bx.x_pt * scale,
                self.area.y + page.y - self.scroll + bx.y_pt * scale,
                (bx.width_pt * scale).max(8.0),
                (bx.height_pt * scale).max(12.0),
            ));
        }
        self.caret_window_rect()
    }

    fn ensure_caret_visible(&mut self) {
        let Some(caret) = self.caret else {
            return;
        };
        let Some(page) = self.page_rects.get(caret.page_index) else {
            return;
        };
        let vp_h = self.area.h;
        if vp_h <= 1.0 {
            return;
        }
        let scale = self.scale_px_per_pt.max(0.01);
        let y = page.y + caret.y_pt * scale;
        let h = (caret.height_pt * scale).max(14.0);
        let margin = 48.0;
        if y < self.scroll + margin {
            self.scroll = (y - margin).max(0.0);
        } else if y + h > self.scroll + vp_h - margin {
            self.scroll = (y + h - vp_h + margin).max(0.0);
        }
        self.clamp_scroll();
    }
}

impl App {
    /// 当前标签是否正以可编辑的 Typst 所见即所得预览显示。
    pub(crate) fn typst_live(&self) -> bool {
        self.editor.active().is_some_and(|doc| {
            doc.preview_kind() == Some(PreviewKind::Typst)
                && doc.preview_mode() == PreviewMode::Preview
                && doc.readonly_reason().is_none()
        })
    }

    /// 当前标签是否正在显示 Typst 预览（仅预览或分栏）。
    pub(crate) fn typst_shown(&self) -> bool {
        self.editor.active().is_some_and(|doc| {
            doc.preview_kind() == Some(PreviewKind::Typst)
                && doc.preview_mode() != PreviewMode::Source
        })
    }

    /// 确保当前窗格的后台 Typst 引擎已启动。
    fn ensure_typst_engine(&mut self) {
        if self.preview.typst.engine.is_some() {
            return;
        }
        let proxy = self.link.proxy.clone();
        let engine = spawn_default(move || {
            if let Some(proxy) = &proxy {
                let _ = proxy.send_event(UserEvent::TypstReady);
            }
        });
        self.preview.typst.engine = Some(engine);
    }

    /// 构造当前活动 Typst 文档的快照、光标字节偏移、选区字节范围与组字范围。
    fn typst_snapshot(&mut self) -> Option<TypstSnapshot> {
        let doc = self.editor.active()?;
        let rope = doc.text().rope()?;
        let path = doc.path.clone();
        let raw = rope.to_string();
        let len_chars = rope.len_chars();
        let sel = Selection::new(
            doc.selection.anchor.min(len_chars),
            doc.selection.head.min(len_chars),
        );
        let from_b = rope.char_to_byte(sel.from());
        let to_b = rope.char_to_byte(sel.to());
        let head_b = rope.char_to_byte(sel.head);

        let preedit = self.preedit_at(Focus::Editor).to_owned();
        let preedit_cursor = self.preedit_cursor(&preedit).map(|c| (c, c));
        let (project_root, project_cfg) = self.project_config_for(path.as_deref());
        let configured_root = project_cfg
            .as_ref()
            .and_then(|c| c.typst_root.as_deref())
            .or(self.config.typst_root.as_deref())
            .map(str::to_owned);

        let build_workspace = |contents: String, rev: usize| -> WorkspaceSnapshot {
            let mut ws = WorkspaceSnapshot::from_path(path.as_deref(), rev, contents);
            if let Some(p) = path.as_deref()
                && p.is_absolute()
                && let Some(root) =
                    resolve_typst_root(p, project_root.as_deref(), configured_root.as_deref())
            {
                ws.root_path = root.to_string_lossy().into_owned();
            }
            ws
        };

        self.preview.typst.source_revision = self.preview.typst.source_revision.wrapping_add(1);
        let rev = self.preview.typst.source_revision;

        if !preedit.is_empty() {
            let spliced = splice_preedit(&raw, from_b, to_b, &preedit, preedit_cursor);
            let workspace = build_workspace(spliced.contents, rev);
            Some(TypstSnapshot {
                workspace,
                caret: spliced.caret_offset,
                selection: None,
                preedit: Some(spliced.preedit_range),
            })
        } else {
            let workspace = build_workspace(raw, rev);
            let range = (!sel.is_empty()).then_some((from_b, to_b));
            Some(TypstSnapshot {
                workspace,
                caret: head_b,
                selection: range,
                preedit: None,
            })
        }
    }

    /// 在绘制前把活动 Typst 文档的状态同步到后台引擎：
    /// - 切换文档、文本版本变化或 IME 组字变化时触发编译；
    /// - 仅光标/选区移动时发 0ms 的 `QueryCaret`；
    /// - 滚动或缩放后按需补渲染缺失/模糊的可见页。
    pub(crate) fn sync_typst(&mut self, dpr: f32) {
        if !self.typst_shown() {
            return;
        }
        let Some((doc_id, revision, selection)) = self
            .editor
            .active()
            .map(|d| (d.id, d.revision, d.selection))
        else {
            return;
        };
        let preedit = self.preedit_at(Focus::Editor).to_owned();
        let preedit_cursor = self.preedit_cursor(&preedit);

        // 0ms 本地扫描光标所在的公式 / 代码块 / `#` 指令区间（即使处于未闭合语法错误中也立即生效）。
        let next_lens = if self.typst_live() {
            self.editor.active().and_then(|doc| {
                let rope = doc.text().rope()?;
                let raw = rope.to_string();
                let head_b = rope.char_to_byte(doc.selection.head.min(rope.len_chars()));
                find_source_lens(&raw, head_b)
            })
        } else {
            None
        };
        let prev_lens = self.preview.typst.lens;
        self.preview.typst.lens = next_lens;
        if next_lens.is_none() {
            self.preview.typst.lens_boxes.clear();
            self.preview.typst.last_lens_anchor = None;
            self.preview.typst.lens_layout = None;
            self.preview.typst.lens_dragging = false;
        } else if prev_lens.is_none() || prev_lens.map(|l| l.kind) != next_lens.map(|l| l.kind) {
            // 进入新的元素时清空旧包围框（同元素内编辑则保留上一帧锚点避免跳动）。
            self.preview.typst.lens_boxes.clear();
        }
        let lens_range = next_lens.map(|l| l.range);

        let doc_changed = self.preview.typst.doc_id != Some(doc_id);
        let needs_initial_compile =
            self.preview.typst.pages.is_empty() && self.preview.typst.compile_gen == 0;
        let text_changed = doc_changed
            || needs_initial_compile
            || self.preview.typst.revision != revision
            || self.preview.typst.seen_preedit != preedit
            || self.preview.typst.seen_preedit_cursor != preedit_cursor;
        let sel_changed = self.preview.typst.seen_selection != Some(selection);

        if doc_changed {
            self.preview.typst.pages.clear();
            self.preview.typst.page_rects.clear();
            self.preview.typst.rendered.clear();
            self.preview.typst.caret = None;
            self.preview.typst.selection_boxes.clear();
            self.preview.typst.preedit_boxes.clear();
            self.preview.typst.lens_boxes.clear();
            self.preview.typst.last_lens_anchor = None;
            self.preview.typst.lens_layout = None;
            self.preview.typst.lens_dragging = false;
            self.preview.typst.scroll = 0.0;
            self.preview.typst.scroll_x = 0.0;
            self.preview.typst.diagnostic = None;
            self.preview.typst.preferred_x = None;
        }

        if text_changed {
            self.ensure_typst_engine();
            if let Some(snap) = self.typst_snapshot() {
                let effective_lens_range =
                    find_source_lens(&snap.workspace.contents, snap.caret).map(|l| l.range);
                self.preview.typst.doc_id = Some(doc_id);
                self.preview.typst.revision = revision;
                self.preview.typst.seen_selection = Some(selection);
                self.preview.typst.seen_preedit = preedit;
                self.preview.typst.seen_preedit_cursor = preedit_cursor;
                self.preview.typst.compile_gen = self.preview.typst.compile_gen.wrapping_add(1);
                let generation = self.preview.typst.compile_gen;
                self.preview.typst.caret_gen = self.preview.typst.caret_gen.wrapping_add(1);
                let render_pages = self.preview.typst.visible_pages();
                let ppi = self.preview.typst.target_ppi(dpr);
                self.preview.typst.last_snapshot = Some(snap.workspace.clone());
                self.preview.typst.blink_epoch = Instant::now();
                if let Some(eng) = &self.preview.typst.engine {
                    eng.send(EngineCmd::Compile {
                        generation,
                        workspace: snap.workspace,
                        render_pages,
                        ppi,
                        pixel_format: PixelFormat::StraightRgba8,
                        caret_offset: snap.caret,
                        selection: snap.selection,
                        preedit_range: snap.preedit,
                        lens_range: effective_lens_range.or(lens_range),
                    });
                }
            }
            return;
        }

        if sel_changed {
            self.ensure_typst_engine();
            if let Some(snap) = self.typst_snapshot() {
                let effective_lens_range =
                    find_source_lens(&snap.workspace.contents, snap.caret).map(|l| l.range);
                self.preview.typst.seen_selection = Some(selection);
                self.preview.typst.caret_gen = self.preview.typst.caret_gen.wrapping_add(1);
                let generation = self.preview.typst.caret_gen;
                self.preview.typst.last_snapshot = Some(snap.workspace.clone());
                self.preview.typst.blink_epoch = Instant::now();
                if let Some(eng) = &self.preview.typst.engine {
                    eng.send(EngineCmd::QueryCaret {
                        generation,
                        workspace: snap.workspace,
                        offset: snap.caret,
                        selection: snap.selection,
                        preedit_range: snap.preedit,
                        lens_range: effective_lens_range.or(lens_range),
                    });
                }
            }
            return;
        }

        // 视口滚动或缩放后，为尚未渲染或分辨率过时的可见页补发渲染请求。
        self.request_missing_typst_pages(dpr);
    }

    fn request_missing_typst_pages(&mut self, dpr: f32) {
        let ppi = self.preview.typst.target_ppi(dpr);
        let generation = self.preview.typst.compile_gen;
        let needed: Vec<usize> = self
            .preview
            .typst
            .visible_pages()
            .into_iter()
            .filter(|&i| {
                i < self.preview.typst.pages.len()
                    && self
                        .preview
                        .typst
                        .rendered
                        .get(&i)
                        .is_none_or(|p| p.generation < generation || (p.ppi - ppi).abs() > 24.0)
            })
            .collect();
        if needed.is_empty() {
            return;
        }
        let Some(workspace) = self.preview.typst.last_snapshot.clone() else {
            return;
        };
        if let Some(eng) = &self.preview.typst.engine {
            eng.send(EngineCmd::RenderPages {
                generation,
                workspace,
                pages: needed,
                ppi,
                pixel_format: PixelFormat::StraightRgba8,
            });
        }
    }

    /// 排空后台 Typst 引擎回传的所有事件并请求重绘。
    pub(in crate::app) fn poll_typst(&mut self) {
        let mut events = Vec::new();
        if let Some(eng) = &self.preview.typst.engine {
            while let Some(ev) = eng.try_recv() {
                events.push(ev);
            }
        }
        if events.is_empty() {
            return;
        }
        for ev in events {
            self.handle_typst_event(ev);
        }
        self.request_redraw();
    }

    fn handle_typst_event(&mut self, ev: EngineEvent) {
        match ev {
            EngineEvent::LayoutReady {
                generation,
                pages,
                caret,
                selection_boxes,
                preedit_boxes,
                lens_boxes,
            } => {
                if generation < self.preview.typst.compile_gen {
                    return;
                }
                self.preview.typst.diagnostic = None;
                let changed = self.preview.typst.pages != pages;
                self.preview.typst.pages = pages;
                if changed && self.preview.typst.area.w > 1.0 {
                    let w = self.preview.typst.area.w;
                    self.preview.typst.lay_out(w);
                }
                self.preview.typst.caret = caret;
                self.preview.typst.selection_boxes = selection_boxes;
                self.preview.typst.preedit_boxes = preedit_boxes;
                if !lens_boxes.is_empty() {
                    self.preview.typst.last_lens_anchor = lens_boxes.first().copied();
                }
                self.preview.typst.lens_boxes = lens_boxes;
                if self.preview.typst.scroll_to_caret {
                    self.preview.typst.scroll_to_caret = false;
                    self.preview.typst.ensure_caret_visible();
                }
            }
            EngineEvent::CaretReady {
                generation,
                caret,
                selection_boxes,
                preedit_boxes,
                lens_boxes,
            } => {
                if generation < self.preview.typst.caret_gen {
                    return;
                }
                self.preview.typst.caret = caret;
                self.preview.typst.selection_boxes = selection_boxes;
                self.preview.typst.preedit_boxes = preedit_boxes;
                if !lens_boxes.is_empty() {
                    self.preview.typst.last_lens_anchor = lens_boxes.first().copied();
                }
                self.preview.typst.lens_boxes = lens_boxes;
                if self.preview.typst.scroll_to_caret {
                    self.preview.typst.scroll_to_caret = false;
                    self.preview.typst.ensure_caret_visible();
                }
            }
            EngineEvent::PageBitmap(bmp) => {
                let dark = self.preview.typst.dark;
                let page = RenderedPage::from_straight_rgba(
                    bmp.width,
                    bmp.height,
                    bmp.bytes,
                    bmp.generation,
                    bmp.ppi,
                    dark,
                );
                self.preview.typst.rendered.insert(bmp.page_index, page);
            }
            EngineEvent::HitResolved {
                seq,
                offset,
                drag,
                clicks,
                extend,
            } => {
                if seq != self.preview.typst.seq {
                    return;
                }
                let Some(byte_off) = offset else {
                    return;
                };
                self.apply_typst_hit(byte_off, drag, clicks, extend);
            }
            EngineEvent::VisualNavResolved {
                seq,
                offset,
                caret,
                preferred_x,
                extend,
            } => {
                if seq != self.preview.typst.seq {
                    return;
                }
                if let Some(px) = preferred_x {
                    self.preview.typst.preferred_x = Some(px);
                }
                if let Some(byte_off) = offset {
                    self.preview.typst.pending_nav = None;
                    self.preview.typst.scroll_to_caret = true;
                    if let Some(c) = caret {
                        self.preview.typst.caret = Some(c);
                    }
                    self.set_typst_caret_byte(byte_off, extend);
                } else if let Some(dir) = self.preview.typst.pending_nav.take() {
                    // 跨大间距/标题/块级公式/隐形指令时 sidecar 可能返回 null，回退到源行移动确保永不卡死。
                    self.fallback_typst_line_move(dir, extend);
                }
            }
            EngineEvent::CommandPlanned {
                seq,
                edits,
                selection_start,
                selection_end,
            } => {
                if seq != self.preview.typst.seq {
                    return;
                }
                self.apply_typst_command_edits(edits, selection_start, selection_end);
            }
            EngineEvent::CompileError {
                generation,
                message,
            } => {
                if generation < self.preview.typst.compile_gen {
                    return;
                }
                self.preview.typst.diagnostic = Some(message);
            }
            EngineEvent::EngineUnavailable(message) => {
                self.preview.typst.diagnostic = Some(message);
            }
        }
    }

    fn apply_typst_hit(&mut self, byte_off: usize, drag: bool, clicks: u32, extend: bool) {
        let Some(doc) = self.editor.active_mut() else {
            return;
        };
        let Some(rope) = doc.text().rope() else {
            return;
        };
        let clamped_b = byte_off.min(rope.len_bytes());
        let ch = rope.byte_to_char(clamped_b);
        let word_sel = (clicks >= 2 && !drag).then(|| movement::word_at(rope, ch));
        self.preview.typst.preferred_x = None;
        self.preview.typst.blink_epoch = Instant::now();
        doc.collapse_selections();
        if let Some((start, end)) = word_sel {
            doc.selection = Selection::new(start, end);
        } else if drag || extend {
            doc.selection = Selection::new(doc.selection.anchor, ch);
        } else {
            doc.selection = Selection::point(ch);
        }
    }

    fn set_typst_caret_byte(&mut self, byte_off: usize, extend: bool) {
        let Some(doc) = self.editor.active_mut() else {
            return;
        };
        let Some(rope) = doc.text().rope() else {
            return;
        };
        let ch = rope.byte_to_char(byte_off.min(rope.len_bytes()));
        doc.collapse_selections();
        let anchor = if extend { doc.selection.anchor } else { ch };
        doc.selection = Selection::new(anchor, ch);
        self.preview.typst.blink_epoch = Instant::now();
    }

    fn apply_typst_command_edits(
        &mut self,
        mut edits: Vec<SourceEdit>,
        selection_start: usize,
        selection_end: usize,
    ) {
        if edits.is_empty() {
            return;
        }
        // 从后往前应用，保持前面各 edit 的字节偏移有效。
        edits.sort_by_key(|a| std::cmp::Reverse(a.start));
        let Some(doc) = self.editor.active_mut() else {
            return;
        };
        if doc.readonly_reason().is_some() {
            return;
        }
        doc.history.begin_group();
        for edit in edits {
            let Some((start_ch, end_ch)) = self.editor.active().and_then(|d| {
                let r = d.text().rope()?;
                let len = r.len_bytes();
                let s = r.byte_to_char(edit.start.min(len));
                let e = r.byte_to_char(edit.end.min(len));
                Some((s, e))
            }) else {
                break;
            };
            self.run_in_range(
                Selection::new(start_ch, end_ch),
                Command::Insert(edit.replacement),
                |_| {},
            );
        }
        if let Some(doc) = self.editor.active_mut() {
            if let Some(rope) = doc.text().rope() {
                let len = rope.len_bytes();
                let a = rope.byte_to_char(selection_start.min(len));
                let h = rope.byte_to_char(selection_end.min(len));
                doc.selection = Selection::new(a, h);
            }
            doc.history.end_group();
        }
        self.preview.typst.blink_epoch = Instant::now();
    }

    /// 窗口坐标 `(x, y)` 点击/拖选 Typst 预览页面（优先命中就地源码透视镜），映射到源文档光标。
    pub(in crate::app) fn click_typst(&mut self, x: f32, y: f32) {
        self.set_focus(Focus::Editor);
        let clicks = self.click_count(x, y);
        let extend = self.pointer.modifiers.shift_key();
        if let Some(layout) = self.preview.typst.lens_layout.as_ref()
            && layout.card.contains(x, y)
            && let Some(byte_off) = layout.hit_byte(x, y)
        {
            self.preview.typst.lens_dragging = true;
            self.pointer.drag = Drag::TypstText;
            self.apply_typst_hit(byte_off, false, clicks.into(), extend);
            self.request_redraw();
            return;
        }
        self.preview.typst.lens_dragging = false;
        if self.hit_test_typst(x, y, false, clicks.into(), extend) {
            self.pointer.drag = Drag::TypstText;
        }
    }

    /// 拖动鼠标扩展 Typst 预览（或源码透视镜）中的选区。
    pub(in crate::app) fn drag_typst(&mut self, x: f32, y: f32) {
        if self.preview.typst.lens_dragging {
            if let Some(byte_off) = self
                .preview
                .typst
                .lens_layout
                .as_ref()
                .and_then(|l| l.hit_byte(x, y))
            {
                self.apply_typst_hit(byte_off, true, 1, true);
                self.request_redraw();
            }
            return;
        }
        let _ = self.hit_test_typst(x, y, true, 1, true);
    }

    fn hit_test_typst(&mut self, x: f32, y: f32, drag: bool, clicks: u32, extend: bool) -> bool {
        let area = self.preview.typst.area;
        if self.preview.typst.page_rects.is_empty() || !area.contains(x, y) && !drag {
            return false;
        }
        let local_x = x - area.x + self.preview.typst.scroll_x;
        let local_y = y - area.y + self.preview.typst.scroll;
        let scale = self.preview.typst.scale_px_per_pt.max(0.01);

        let mut best_idx = 0;
        let mut best_dist = f32::INFINITY;
        for (i, r) in self.preview.typst.page_rects.iter().enumerate() {
            let dist = if local_y < r.y {
                r.y - local_y
            } else if local_y > r.bottom() {
                local_y - r.bottom()
            } else {
                0.0
            };
            if dist < best_dist {
                best_dist = dist;
                best_idx = i;
            }
        }
        let Some(page_rect) = self.preview.typst.page_rects.get(best_idx).copied() else {
            return false;
        };
        let Some(metrics) = self.preview.typst.pages.get(best_idx).copied() else {
            return false;
        };
        let x_pt = ((local_x - page_rect.x) / scale).clamp(0.0, metrics.width_pt);
        let y_pt = ((local_y - page_rect.y) / scale).clamp(0.0, metrics.height_pt);

        self.ensure_typst_engine();
        let Some(snap) = self.typst_snapshot() else {
            return false;
        };
        let workspace = snap.workspace;
        self.preview.typst.seq = self.preview.typst.seq.wrapping_add(1);
        let seq = self.preview.typst.seq;
        if let Some(eng) = &self.preview.typst.engine {
            eng.send(EngineCmd::HitTest {
                seq,
                workspace,
                page_index: best_idx,
                x_pt: f64::from(x_pt),
                y_pt: f64::from(y_pt),
                drag,
                clicks,
                extend,
            });
        }
        true
    }

    /// 滚轮滚动 Typst 预览（逻辑像素，向下/向右滚动为负）。
    pub(crate) fn scroll_typst_by(&mut self, dx: f32, dy: f32) {
        self.preview.typst.scroll -= dy;
        self.preview.typst.scroll_x -= dx;
        self.preview.typst.clamp_scroll();
        self.request_redraw();
    }

    /// 缩放 Typst 预览（`Some(true)` 放大、`Some(false)` 缩小、`None` 重置 100%）。
    pub(crate) fn zoom_typst(&mut self, up: Option<bool>) {
        let next = match up {
            Some(true) => (self.preview.typst.zoom * 1.12).clamp(ZOOM_RANGE.0, ZOOM_RANGE.1),
            Some(false) => (self.preview.typst.zoom / 1.12).clamp(ZOOM_RANGE.0, ZOOM_RANGE.1),
            None => 1.0,
        };
        if (next - self.preview.typst.zoom).abs() < 1e-4 {
            return;
        }
        self.preview.typst.zoom = next;
        let w = self.preview.typst.area.w;
        if w > 1.0 {
            self.preview.typst.lay_out(w);
        }
        self.request_redraw();
    }

    /// Typst 所见即所得预览的键盘拦截：
    /// - `↑` / `↓` 走视觉行导航；
    /// - `Enter` 智能分段/列表续行；
    /// - `⌘B` / `⌘I` / `⇧⌘X` 走语义格式化命令；
    /// - `⌘+` / `⌘-` / `⌘0` 缩放；
    ///
    /// 其余普通字符、退格、左右移动、复制粘贴、撤销重做交给 Winc 原生编辑引擎直接作用于文档。
    pub(in crate::app) fn typst_key(&mut self, key: &Key, cmd: bool) -> bool {
        if !self.typst_live() {
            return false;
        }
        let shift = self.pointer.modifiers.shift_key();
        let alt = self.pointer.modifiers.alt_key();

        if cmd && !alt {
            match key {
                Key::Character(c) if c.eq_ignore_ascii_case("b") && !shift => {
                    self.request_typst_command(TypstCommand::ToggleStrong);
                    return true;
                }
                Key::Character(c) if c.eq_ignore_ascii_case("i") && !shift => {
                    self.request_typst_command(TypstCommand::ToggleEmphasis);
                    return true;
                }
                Key::Character(c) if c.eq_ignore_ascii_case("x") && shift => {
                    self.request_typst_command(TypstCommand::ToggleStrikethrough);
                    return true;
                }
                Key::Character(c) if c == "=" || c == "+" => {
                    self.zoom_typst(Some(true));
                    return true;
                }
                Key::Character(c) if c == "-" => {
                    self.zoom_typst(Some(false));
                    return true;
                }
                Key::Character(c) if c == "0" => {
                    self.zoom_typst(None);
                    return true;
                }
                _ => {}
            }
        }
        if cmd || alt {
            return false;
        }

        let in_multiline_lens = self.preview.typst.lens.is_some_and(|span| {
            self.editor
                .active()
                .and_then(|d| d.text().rope())
                .is_some_and(|r| {
                    let end = span.range.1.min(r.len_bytes());
                    let start = span.range.0.min(end);
                    r.byte_slice(start..end).chars().any(|c| c == '\n')
                })
        });

        match key {
            Key::Named(NamedKey::Escape) if self.preview.typst.lens.is_some() => {
                if let Some(span) = self.preview.typst.lens {
                    // 退出当前公式/代码块：把光标移到闭合符后（不丢失任何已编辑内容）。
                    self.set_typst_caret_byte(span.range.1, false);
                    self.request_redraw();
                    return true;
                }
                false
            }
            Key::Named(NamedKey::ArrowUp) => {
                if in_multiline_lens {
                    return false;
                }
                self.request_typst_visual_nav(NavDirection::Up, shift);
                true
            }
            Key::Named(NamedKey::ArrowDown) => {
                if in_multiline_lens {
                    return false;
                }
                self.request_typst_visual_nav(NavDirection::Down, shift);
                true
            }
            Key::Named(NamedKey::PageUp) => {
                let step = (self.preview.typst.area.h * 0.85).max(ARROW_STEP);
                self.scroll_typst_by(0.0, step);
                true
            }
            Key::Named(NamedKey::PageDown) => {
                let step = (self.preview.typst.area.h * 0.85).max(ARROW_STEP);
                self.scroll_typst_by(0.0, -step);
                true
            }
            Key::Named(NamedKey::Enter) if !shift => {
                if let Some(span) = self.preview.typst.lens {
                    if span.kind.is_block() {
                        self.run(Command::Insert("\n".to_owned()));
                    } else if span.closed {
                        // 行内公式/行内代码按 Enter 直接跳出闭合符，手感贴合 Typora。
                        self.set_typst_caret_byte(span.range.1, false);
                    } else {
                        self.run(Command::Insert("\n".to_owned()));
                    }
                    self.request_redraw();
                    return true;
                }
                if let Some(insertion) = self.typst_smart_newline() {
                    self.run(Command::Insert(insertion));
                    return true;
                }
                false
            }
            Key::Named(NamedKey::Enter) if shift => {
                if self.preview.typst.lens.is_some() {
                    self.run(Command::Insert("\n".to_owned()));
                } else {
                    self.run(Command::Insert(" \\\n".to_owned()));
                }
                true
            }
            _ => false,
        }
    }

    fn typst_smart_newline(&self) -> Option<String> {
        let doc = self.editor.active()?;
        let rope = doc.text().rope()?;
        let at = doc.selection.from().min(rope.len_chars());
        let line_idx = rope.char_to_line(at);
        let line_start = rope.line_to_char(line_idx);
        let before = rope.slice(line_start..at).to_string();
        let full = crate::app::preview::line_text(rope, line_idx);
        Some(smart_newline(&before, &full))
    }

    fn request_typst_visual_nav(&mut self, direction: NavDirection, extend: bool) {
        self.ensure_typst_engine();
        let Some(snap) = self.typst_snapshot() else {
            return;
        };
        let (workspace, offset) = (snap.workspace, snap.caret);
        let preferred_x = self
            .preview
            .typst
            .preferred_x
            .or_else(|| self.preview.typst.caret.map(|c| f64::from(c.x_pt)));
        self.preview.typst.preferred_x = preferred_x;
        self.preview.typst.pending_nav = Some(direction);
        self.preview.typst.seq = self.preview.typst.seq.wrapping_add(1);
        let seq = self.preview.typst.seq;
        let origin = self.preview.typst.caret;
        // `tylina-tinymist` 的 `up`/`down` 视觉逐行移动使用 `granularity: "character"`
        //（`visualLine` 仅用于 `left`/`right` 跳转到视觉行首/行尾）。
        let granularity = match direction {
            NavDirection::Up | NavDirection::Down => NavGranularity::Character,
            NavDirection::Left | NavDirection::Right => NavGranularity::VisualLine,
        };
        if let Some(eng) = &self.preview.typst.engine {
            eng.send(EngineCmd::VisualNav {
                seq,
                workspace,
                offset,
                direction,
                granularity,
                origin,
                preferred_x,
                extend,
            });
        }
    }

    /// 当 `documentTargetForVisualNavigation` 跨块返回 `None` 时的保底源行上下移动。
    fn fallback_typst_line_move(&mut self, direction: NavDirection, extend: bool) {
        let Some(doc) = self.editor.active_mut() else {
            return;
        };
        let Some(rope) = doc.text().rope() else {
            return;
        };
        let total_lines = rope.len_lines();
        if total_lines == 0 {
            return;
        }
        let head = doc.selection.head.min(rope.len_chars());
        let cur_line = rope.char_to_line(head);
        let cur_col = head - rope.line_to_char(cur_line);

        let target_line = match direction {
            NavDirection::Up => {
                if cur_line == 0 {
                    return;
                }
                let mut l = cur_line - 1;
                while l > 0 && crate::app::preview::line_text(rope, l).trim().is_empty() {
                    l -= 1;
                }
                l
            }
            NavDirection::Down => {
                if cur_line + 1 >= total_lines {
                    return;
                }
                let mut l = cur_line + 1;
                while l + 1 < total_lines
                    && crate::app::preview::line_text(rope, l).trim().is_empty()
                {
                    l += 1;
                }
                l
            }
            NavDirection::Left | NavDirection::Right => return,
        };

        let line_start = rope.line_to_char(target_line);
        let line_len = crate::app::preview::line_text(rope, target_line)
            .chars()
            .count();
        let next_head = line_start + cur_col.min(line_len);
        doc.collapse_selections();
        let anchor = if extend {
            doc.selection.anchor
        } else {
            next_head
        };
        doc.selection = Selection::new(anchor, next_head);
        self.preview.typst.scroll_to_caret = true;
        self.preview.typst.blink_epoch = Instant::now();
    }

    fn request_typst_command(&mut self, command: TypstCommand) {
        self.ensure_typst_engine();
        let Some(snap) = self.typst_snapshot() else {
            return;
        };
        let workspace = snap.workspace;
        let Some((start_offset, end_offset)) = self.editor.active().and_then(|d| {
            let r = d.text().rope()?;
            let len = r.len_chars();
            Some((
                r.char_to_byte(d.selection.from().min(len)),
                r.char_to_byte(d.selection.to().min(len)),
            ))
        }) else {
            return;
        };
        self.preview.typst.seq = self.preview.typst.seq.wrapping_add(1);
        let seq = self.preview.typst.seq;
        if let Some(eng) = &self.preview.typst.engine {
            eng.send(EngineCmd::RunCommand {
                seq,
                workspace,
                start_offset,
                end_offset,
                command,
            });
        }
    }
}
