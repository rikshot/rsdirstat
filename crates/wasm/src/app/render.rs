use super::dom::window_inner_size;
use super::*;
use crate::logic::{Look, leaf_font_size};

impl TreemapApp {
    pub(super) fn schedule_tick(&mut self) -> Result<(), JsValue> {
        if self.surface.raf_pending {
            return Ok(());
        }
        self.surface.raf_pending = true;
        self.window
            .request_animation_frame(self.callbacks.tick.as_ref().unchecked_ref())?;
        Ok(())
    }

    /// Draw again on the next frame: the hover overlay, and with `buffer` the treemap under it too.
    pub(super) fn redraw(&mut self, buffer: bool) -> Result<(), JsValue> {
        self.view.buffer_dirty |= buffer;
        self.view.dirty = true;
        self.schedule_tick()
    }

    pub(super) fn tick(&mut self) -> Result<(), JsValue> {
        self.surface.raf_pending = false;
        if self.view.dirty || self.view.zoom_anim.is_some() {
            self.render()?;
            self.view.dirty = self.view.buffer_dirty;
        }
        if self.view.zoom_anim.is_some() || self.view.dirty {
            self.schedule_tick()?;
        }
        Ok(())
    }

    pub(super) fn render(&mut self) -> Result<(), JsValue> {
        let now = self.now();
        if let Some(zoom_anim) = &mut self.view.zoom_anim {
            self.surface.ctx.set_fill_style_str(BACKGROUND);
            self.surface
                .ctx
                .fill_rect(0.0, 0.0, self.surface.canvas_width, self.surface.canvas_height);
            let progress = ((now - zoom_anim.start_time) / ZOOM_DURATION).min(1.0);
            zoom_anim
                .plan
                .interpolate_into(ease_out(progress), &mut zoom_anim.frame);
            draw_zoom_frame(&self.surface.ctx, &zoom_anim.plan, &zoom_anim.frame)?;
            // `tick` keeps scheduling frames while the animation is live.
            if progress >= 1.0 {
                self.view.zoom_anim = None;
                self.view.buffer_dirty = true;
            }
        } else {
            let drew_buffer = self.view.buffer_dirty;
            if drew_buffer {
                self.surface.buffer_context.set_fill_style_str(BACKGROUND);
                self.surface
                    .buffer_context
                    .fill_rect(0.0, 0.0, self.surface.canvas_width, self.surface.canvas_height);
                draw_rects(&self.surface.buffer_context, &self.view.rects)?;
                self.view.buffer_dirty = false;
                self.surface
                    .canvas
                    .set_attribute("data-rendered-seq", &self.view.layout_seq.to_string())?;
            }
            self.surface.ctx.set_transform(1.0, 0.0, 0.0, 1.0, 0.0, 0.0)?;
            self.surface
                .ctx
                .draw_image_with_html_canvas_element(&self.surface.buffer_canvas, 0.0, 0.0)?;
            scale_to_device(&self.surface.ctx, self.surface.pixel_ratio)?;
            let hover = self.view.hover.as_ref();
            draw_hover_overlay(
                &self.surface.ctx,
                hover.and_then(|hover| self.view.rects.get(hover.hovered_index)),
                hover.map_or(&[], |hover| &hover.hovered_ancestor_indices),
                &self.view.rects,
            )?;
            // The layouts that came in are drawn: what they took the page, so that the server sends
            // no more of them than it has time for.
            if drew_buffer && let Some(handled) = self.view.undrawn_cost.take() {
                let ms = (handled + self.now() - now).round() as u32;
                self.send_message(ClientMessage::Drawn { ms })?;
            }
        }
        Ok(())
    }

    pub(super) fn resize(&mut self) -> Result<(), JsValue> {
        let (width, inner_height) = window_inner_size(&self.window)?;
        let height = inner_height - BREADCRUMB_HEIGHT - TOOLBAR_HEIGHT - PATH_BAR_HEIGHT;
        let surface = &mut self.surface;
        let style = surface.canvas.style();
        style.set_property("width", &format!("{width}px"))?;
        style.set_property("height", &format!("{height}px"))?;
        surface.canvas_width = width;
        surface.canvas_height = height;
        // Resizing a canvas resets its context's transform, so both are scaled again after.
        for canvas in [&surface.canvas, &surface.buffer_canvas] {
            canvas.set_width((width * surface.pixel_ratio).round() as u32);
            canvas.set_height((height * surface.pixel_ratio).round() as u32);
        }
        scale_to_device(&surface.ctx, surface.pixel_ratio)?;
        scale_to_device(&surface.buffer_context, surface.pixel_ratio)?;
        self.scroll_breadcrumb_to_end();

        self.redraw(true)?;
        self.send_viewport()
    }

    pub(super) fn handle_resize(&mut self) -> Result<(), JsValue> {
        self.surface.pixel_ratio = effective_pixel_ratio(&self.window);
        self.resize()
    }

    /// Hear of the next change of `devicePixelRatio`. Moving the window to a display of another
    /// density changes it without a resize event, and the canvas would stay drawn at the old one,
    /// blurry. The listener fires once, when the ratio stops matching, and is set up again for the
    /// new one.
    pub(super) fn watch_pixel_ratio(&self) -> Result<(), JsValue> {
        let query = format!("(resolution: {}dppx)", self.surface.pixel_ratio);
        if let Some(list) = self.window.match_media(&query)? {
            let options = web_sys::AddEventListenerOptions::new();
            options.set_once(true);
            list.add_event_listener_with_callback_and_add_event_listener_options(
                "change",
                self.callbacks.pixel_ratio.as_ref().unchecked_ref(),
                &options,
            )?;
        }
        Ok(())
    }

    pub(super) fn handle_pixel_ratio_change(&mut self) -> Result<(), JsValue> {
        self.handle_resize()?;
        self.watch_pixel_ratio()
    }
}

/// Scale `ctx` so it draws in CSS pixels on a canvas of `pixel_ratio` device pixels to each.
fn scale_to_device(ctx: &CanvasRenderingContext2d, pixel_ratio: f64) -> Result<(), JsValue> {
    ctx.set_transform(pixel_ratio, 0.0, 0.0, pixel_ratio, 0.0, 0.0)
}

fn ease_out(progress: f64) -> f64 {
    1.0 - (1.0 - progress).powi(3)
}

/// The part of `bounds` a rect is drawn in: inside the `GAP` that separates it from its
/// neighbours.
fn inset(bounds: &Bounds) -> (f64, f64, f64, f64) {
    (
        bounds.x + GAP,
        bounds.y + GAP,
        (bounds.w - GAP * 2.0).max(0.0),
        (bounds.h - GAP * 2.0).max(0.0),
    )
}

/// Whether a rect is big enough to draw at all.
fn is_drawn(bounds: &Bounds) -> bool {
    bounds.w >= wire::MIN_DRAWN_SIDE && bounds.h >= wire::MIN_DRAWN_SIDE
}

fn truncate_label(ctx: &CanvasRenderingContext2d, label: &str, max_width: f64) -> Result<(String, f64), JsValue> {
    let text_width = ctx.measure_text(label)?.width();
    if text_width <= max_width {
        return Ok((label.to_string(), text_width));
    }
    // Linear estimate, then shrink until it actually fits. The estimate is approximate for
    // proportional fonts, so without the shrink loop the result could still exceed max_width and the
    // caller would draw nothing rather than an ellipsized label.
    let chars: Vec<char> = label.chars().collect();
    let mut count = (((chars.len() as f64) * (max_width - 10.0)) / text_width)
        .floor()
        .clamp(1.0, chars.len() as f64) as usize;
    loop {
        let candidate: String = chars[..count].iter().collect::<String>() + "…";
        let candidate_width = ctx.measure_text(&candidate)?.width();
        if candidate_width <= max_width || count == 1 {
            return Ok((candidate, candidate_width));
        }
        count -= 1;
    }
}

/// Tracks the last `fillStyle`/`font` set on the context so we can skip redundant assignments.
/// Setting either re-parses a string in the engine (a CSS colour, a font shorthand), so deduping
/// across colour-batched draws is a real saving. Both are `'static` strings, constant or interned
/// (`hsl`, `label_font`), so none is made only to be compared.
#[derive(Default)]
struct DrawState {
    fill: Option<&'static str>,
    font: Option<&'static str>,
}

impl DrawState {
    fn fill(&mut self, ctx: &CanvasRenderingContext2d, color: &'static str) {
        if self.fill != Some(color) {
            ctx.set_fill_style_str(color);
            self.fill = Some(color);
        }
    }

    fn font(&mut self, ctx: &CanvasRenderingContext2d, font: &'static str) {
        if self.font != Some(font) {
            ctx.set_font(font);
            self.font = Some(font);
        }
    }
}

/// The labels' font at `size` px, bold for a name or regular for a file's size, formatted once per
/// distinct value and then shared, as `hsl` shares colours: labels come in a handful of sizes, and
/// a string made per label would only be compared and dropped.
fn label_font(bold: bool, size: i32) -> &'static str {
    thread_local! {
        static CACHE: RefCell<HashMap<(bool, i32), &'static str>> = RefCell::new(HashMap::new());
    }
    CACHE.with(|cache| {
        *cache.borrow_mut().entry((bold, size)).or_insert_with(|| {
            let weight = if bold { "600 " } else { "" };
            Box::leak(format!("{weight}{size}px {FONT}").into_boxed_str())
        })
    })
}

/// The labels' colours: white, less opaque for a size than for the name it goes with.
const HEADER_NAME_FILL: &str = "rgba(255,255,255,0.85)";
const HEADER_SIZE_FILL: &str = "rgba(255,255,255,0.45)";
const LEAF_NAME_FILL: &str = "rgba(255,255,255,0.92)";
const LEAF_SIZE_FILL: &str = "rgba(255,255,255,0.55)";

/// Fill an axis-aligned box. Above `ROUND_MIN` in both dimensions we use a rounded `fill()` path
/// (the corner radius is visible); below it a plain `fillRect`, which the rasterizer blits without
/// the anti-aliased convex-edge walking that dominates rounded-path fills.
fn fill_shape(ctx: &CanvasRenderingContext2d, x: f64, y: f64, w: f64, h: f64) -> Result<(), JsValue> {
    if w >= ROUND_MIN && h >= ROUND_MIN {
        let radius = RADIUS.min(w / 2.0).min(h / 2.0);
        ctx.begin_path();
        ctx.round_rect_with_f64(x, y, w, h, radius)?;
        ctx.fill();
    } else {
        ctx.fill_rect(x, y, w, h);
    }
    Ok(())
}

/// Fill the body of the rect at `bounds`.
fn fill_body(
    ctx: &CanvasRenderingContext2d,
    state: &mut DrawState,
    bounds: &Bounds,
    fill: &'static str,
) -> Result<(), JsValue> {
    let (x, y, w, h) = inset(bounds);
    if w < 0.5 || h < 0.5 {
        return Ok(());
    }
    state.fill(ctx, fill);
    fill_shape(ctx, x, y, w, h)
}

/// Fill the header strip of the container at `bounds`, on top of its body.
fn fill_header(
    ctx: &CanvasRenderingContext2d,
    state: &mut DrawState,
    bounds: &Bounds,
    look: &Look,
) -> Result<(), JsValue> {
    let (x, y, w, h) = inset(bounds);
    let header_height = look.header_height - GAP;
    if w < 4.0 || h < 4.0 || header_height <= 0.0 {
        return Ok(());
    }
    state.fill(ctx, look.header_fill);
    fill_shape(ctx, x, y, w, header_height)
}

/// Render all rects in colour-batched passes. Bodies are filled in depth order (a parent's
/// background is drawn before the children that sit on top of it) and grouped by colour within a
/// depth, so `fillStyle` is set roughly once per colour rather than once per rect. Rects have no
/// borders: the `GAP` between them separates them (a hovered rect is outlined by the overlay).
fn draw_rects(ctx: &CanvasRenderingContext2d, rects: &[RenderRect]) -> Result<(), JsValue> {
    let mut state = DrawState::default();

    let mut order: Vec<usize> = (0..rects.len()).filter(|&i| is_drawn(&rects[i].bounds())).collect();
    // Colours are interned (`hsl`), so equal ones are the same string: grouping them by address
    // groups them as well as comparing their text, at a fraction of the cost.
    order.sort_unstable_by_key(|&i| (rects[i].depth, rects[i].fill.as_ptr()));

    // Pass 1 — bodies.
    for &i in &order {
        fill_body(ctx, &mut state, &rects[i].bounds(), rects[i].fill)?;
    }

    // Pass 2 — container headers. Headers sit on their own body and never overlap other rects, so a
    // single colour-sorted pass is safe regardless of depth.
    let mut headers: Vec<usize> = order
        .iter()
        .copied()
        .filter(|&i| rects[i].header_height > 0.0)
        .collect();
    headers.sort_unstable_by_key(|&i| rects[i].header_fill.as_ptr());
    for &i in &headers {
        fill_header(ctx, &mut state, &rects[i].bounds(), &rects[i].look())?;
    }

    // Pass 3 — labels.
    draw_labels(ctx, &mut state, rects, &order)
}

/// Draw a frame of a navigation zoom: the bodies and header strips of the rects at `frame`, as
/// `draw_rects` would, in the order the plan sorted them in once for every frame. No labels: text
/// is the costliest per-rect work and is illegible mid-transition, so it waits until the view
/// settles.
fn draw_zoom_frame(ctx: &CanvasRenderingContext2d, plan: &InterpolationPlan, frame: &[Bounds]) -> Result<(), JsValue> {
    let mut state = DrawState::default();
    for (index, bounds) in frame.iter().enumerate() {
        if is_drawn(bounds) {
            fill_body(ctx, &mut state, bounds, plan.look(index).fill)?;
        }
    }
    for &index in plan.headers() {
        if is_drawn(&frame[index]) {
            fill_header(ctx, &mut state, &frame[index], plan.look(index))?;
        }
    }
    Ok(())
}

/// A container's size, drawn after its name in the header strip, once every name is drawn.
struct HeaderSize {
    font: &'static str,
    text: String,
    x: f64,
    y: f64,
}

/// Draw the labels of the rects at `order`: a container's name and size in its header strip, and a
/// file's (or a folder drawn as one block's) name and size at its top left.
///
/// Each kind of label is drawn in a pass of its own, by font size, so the context's font, fill
/// and baseline are each set about once a pass rather than once or twice a label: setting any of
/// them re-parses a string in the engine. Every label is white at some opacity, and white over
/// white looks the same in either order, so this draws the same picture as labelling each rect in
/// turn.
fn draw_labels(
    ctx: &CanvasRenderingContext2d,
    state: &mut DrawState,
    rects: &[RenderRect],
    order: &[usize],
) -> Result<(), JsValue> {
    // The labelled rects, with the font size of their names.
    let mut containers: Vec<(i32, usize)> = Vec::new();
    let mut leaves: Vec<(i32, usize)> = Vec::new();
    for &index in order {
        let rect = &rects[index];
        let (_, _, w, h) = inset(&rect.bounds());
        if w < 4.0 || h < 4.0 {
            continue;
        }
        if rect.kind.is_container() {
            let visible_header_height = rect.header_height - GAP;
            if rect.header_height > 0.0 && w - 8.0 > 20.0 && visible_header_height > 8.0 {
                let font_size = 12.0f64.min((visible_header_height - 4.0).max(8.0)).round() as i32;
                containers.push((font_size, index));
            }
        } else if let Some(font_size) = leaf_font_size(w - 8.0, h - 4.0, rect.name.chars().count()) {
            leaves.push((font_size, index));
        }
    }
    containers.sort_by_key(|&(font_size, _)| font_size);
    leaves.sort_by_key(|&(font_size, _)| font_size);

    // Containers' names, in the middle of their header strips, and then their sizes after them
    // where both fit.
    ctx.set_text_baseline("middle");
    state.fill(ctx, HEADER_NAME_FILL);
    let mut sizes = Vec::new();
    for &(font_size, index) in &containers {
        let rect = &rects[index];
        let (x, y, w, _) = inset(&rect.bounds());
        let available_width = w - 8.0;
        let font = label_font(true, font_size);
        state.font(ctx, font);
        let (label, text_width) = truncate_label(ctx, &rect.name, available_width)?;
        if text_width > available_width {
            continue;
        }
        let middle = y + (rect.header_height - GAP) / 2.0;
        ctx.fill_text(&label, x + 4.0, middle)?;
        let text = format!("  {}", format_size(rect.size));
        if text_width + ctx.measure_text(&text)?.width() <= available_width {
            sizes.push(HeaderSize {
                font,
                text,
                x: x + 4.0 + text_width,
                y: middle,
            });
        }
    }
    state.fill(ctx, HEADER_SIZE_FILL);
    for size in &sizes {
        state.font(ctx, size.font);
        ctx.fill_text(&size.text, size.x, size.y)?;
    }

    // Leaves' names at their tops, and then their sizes below, in a smaller, regular font.
    ctx.set_text_baseline("top");
    state.fill(ctx, LEAF_NAME_FILL);
    for &(font_size, index) in &leaves {
        let rect = &rects[index];
        let (x, y, w, _) = inset(&rect.bounds());
        let available_width = w - 8.0;
        state.font(ctx, label_font(true, font_size));
        let (label, text_width) = truncate_label(ctx, &rect.name, available_width)?;
        if text_width <= available_width {
            ctx.fill_text(&label, x + 4.0, y + 3.0)?;
        }
    }
    state.fill(ctx, LEAF_SIZE_FILL);
    for &(font_size, index) in &leaves {
        let rect = &rects[index];
        let (x, y, w, h) = inset(&rect.bounds());
        if h - 4.0 <= 26.0 || rect.size == 0 {
            continue;
        }
        state.font(ctx, label_font(false, (font_size - 2).max(8)));
        let text = format_size(rect.size);
        if ctx.measure_text(&text)?.width() <= w - 8.0 {
            ctx.fill_text(&text, x + 4.0, y + 3.0 + font_size as f64 + 2.0)?;
        }
    }
    Ok(())
}

fn draw_hover_overlay(
    ctx: &CanvasRenderingContext2d,
    hovered_rect: Option<&RenderRect>,
    hovered_ancestor_indices: &[usize],
    rects: &[RenderRect],
) -> Result<(), JsValue> {
    for &index in hovered_ancestor_indices {
        let Some(rect) = rects.get(index) else {
            continue;
        };
        let (x, y, w, h) = inset(&rect.bounds());
        if w > 0.0 && h > 0.0 {
            let radius = RADIUS.min(w / 2.0).min(h / 2.0);
            if rect.header_height > 0.0 {
                ctx.begin_path();
                ctx.round_rect_with_f64(x, y, w, rect.header_height - GAP, radius)?;
                ctx.set_fill_style_str("rgba(255,255,255,0.05)");
                ctx.fill();
            }
            ctx.begin_path();
            ctx.round_rect_with_f64(x, y, w, h, radius)?;
            ctx.set_stroke_style_str("rgba(255,255,255,0.3)");
            ctx.set_line_width(1.0);
            ctx.stroke();
        }
    }

    if let Some(rect) = hovered_rect {
        let (x, y, w, h) = inset(&rect.bounds());
        if w > 0.0 && h > 0.0 {
            let radius = RADIUS.min(w / 2.0).min(h / 2.0);
            let fill_height = if rect.header_height > 0.0 {
                rect.header_height - GAP
            } else {
                h
            };
            ctx.begin_path();
            ctx.round_rect_with_f64(x, y, w, fill_height, radius)?;
            ctx.set_fill_style_str("rgba(255,255,255,0.08)");
            ctx.fill();
            ctx.begin_path();
            ctx.round_rect_with_f64(x, y, w, h, radius)?;
            ctx.set_stroke_style_str("rgba(255,255,255,0.7)");
            ctx.set_line_width(1.5);
            ctx.stroke();
        }
    }
    Ok(())
}
