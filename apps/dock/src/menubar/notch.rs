//! Modular expanded notch hub (Media, Clipboard, File Shelf) and GPU-driven
//! expand/collapse lifecycle, kept isolated from `menubar.rs` for clean upstream merges.

use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::Result;
use muelle_shell::system;
use windows::{
    Foundation::{TimeSpan, TypedEventHandler},
    UI::{
        Color,
        Composition::{
            CompositionBatchTypes, CompositionSurfaceBrush, ContainerVisual, VisualCollection,
        },
    },
    Win32::{
        Foundation::{HWND, LPARAM, POINT, WPARAM},
        System::Ole::{DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE},
        UI::{
            Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent},
            WindowsAndMessaging::{GetCursorPos, KillTimer, PostMessageW, SetTimer, WM_APP},
        },
    },
    core::{Interface, h},
};
use windows_numerics::{Vector2, Vector3};

use super::{
    ExitAnimation, Gfx, Island, IslandAction, IslandGeometry, IslandHit, MediaControl, MenuBar,
    Span, Track, add_panel_text, add_rounded_box, add_visual, clipboard, hit_zones, rgba,
    set_hit_zones, shelf, track_title,
};
use crate::gfx::Ink;

pub(super) const HOVER_TIMER: usize = 8;
pub(super) const COLLAPSE_TIMER: usize = 9;
pub(super) const COLLAPSE_DONE: u32 = WM_APP + 54;

pub(super) const HOVER_OPEN_DELAY_MS: u32 = 120;
const HOVER_CLICK_GUARD_MS: u64 = 400;
const EXPAND_MS: u32 = 180;
const COLLAPSE_MS: u32 = 140;
// Recovery only; normal completion comes from the compositor batch.
const COLLAPSE_FALLBACK_MS: u32 = COLLAPSE_MS + 200;

pub(super) const PANEL_WIDTH: f32 = 420.0;
const HEADER_HEIGHT: f32 = 44.0;
const COMPACT_ANCHOR_WIDTH: f32 = 132.0;
const COMPACT_HUB_WIDTH: f32 = 34.0;

/// Active section inside the expanded native notch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum NotchTab {
    #[default]
    Media,
    Clipboard,
    FileShelf,
}

impl NotchTab {
    pub(super) const ALL: [Self; 3] = [Self::Media, Self::Clipboard, Self::FileShelf];

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Media => "Media",
            Self::Clipboard => "Clipboard",
            Self::FileShelf => "File Shelf",
        }
    }

    pub(super) const fn glyph(self) -> char {
        match self {
            Self::Media => '\u{E8D6}',     // MusicNote
            Self::Clipboard => '\u{E77F}', // Paste
            Self::FileShelf => '\u{E8B7}', // Folder
        }
    }
}

/// Geometry and theme values handed to each modular notch section view.
#[derive(Clone, Copy)]
pub(super) struct ViewBounds {
    pub width: f32,
    pub top: f32,
    pub height: f32,
    pub scale: f32,
    pub light: bool,
    pub ink: Ink,
    pub control_fill: Color,
    pub border: Color,
}

impl ViewBounds {
    fn px(self, logical: f32) -> f32 {
        (logical * self.scale).round()
    }
}

/// Live state passed into each modular notch section when rendering.
pub(super) struct ViewContext<'a> {
    pub bounds: ViewBounds,
    pub geometry: IslandGeometry,
    pub track: Option<&'a Track>,
    pub cover: Option<&'a CompositionSurfaceBrush>,
    pub clipboard: Option<&'a clipboard::ClipboardHistory>,
    pub clipboard_scroll: usize,
    pub copied_index: Option<usize>,
    pub shelf: Option<&'a shelf::FileShelf>,
    pub shelf_scroll: usize,
    pub shelf_drag_hovering: bool,
    pub hits: &'a mut Vec<IslandHit>,
}

/// Contract implemented by each section rendered inside the expanded notch.
pub(super) trait NotchView {
    fn tab(&self) -> NotchTab;
    fn content_height(&self) -> f32;
    fn render(
        &self,
        gfx: &Gfx,
        layers: &VisualCollection,
        ctx: &mut ViewContext<'_>,
    ) -> Result<()>;
}

struct MediaView;

impl NotchView for MediaView {
    fn tab(&self) -> NotchTab {
        NotchTab::Media
    }

    fn content_height(&self) -> f32 {
        144.0
    }

    fn render(
        &self,
        gfx: &Gfx,
        layers: &VisualCollection,
        ctx: &mut ViewContext<'_>,
    ) -> Result<()> {
        let bounds = ctx.bounds;
        let c = &gfx.compositor;
        let pad = bounds.px(14.0);
        let card_w = (bounds.width - pad * 2.0).max(0.0);
        let card_h = (bounds.height - bounds.px(20.0)).max(0.0);
        let card_y = bounds.top + bounds.px(8.0);
        add_rounded_box(
            c,
            layers,
            pad,
            card_y,
            card_w,
            card_h,
            bounds.px(12.0),
            bounds.control_fill,
            Some(bounds.border),
        )?;

        let Some(track) = ctx.track else {
            return render_empty_card(
                gfx,
                layers,
                bounds,
                pad,
                card_y,
                card_h,
                NotchTab::Media.glyph(),
                "Nothing playing",
                "Play audio or video to control it from the notch",
            );
        };

        let art_size = bounds.px(56.0);
        let art_x = pad + bounds.px(14.0);
        let art_y = card_y + bounds.px(14.0);
        if let Some(cover) = ctx.cover {
            let clip_host = c.CreateContainerVisual()?;
            clip_host.SetSize(Vector2::new(art_size, art_size))?;
            clip_host.SetOffset(Vector3::new(art_x.round(), art_y.round(), 0.0))?;
            let outline = c.CreateRoundedRectangleGeometry()?;
            outline.SetSize(Vector2::new(art_size, art_size))?;
            let radius = bounds.px(10.0);
            outline.SetCornerRadius(Vector2::new(radius, radius))?;
            clip_host.SetClip(&c.CreateGeometricClipWithGeometry(&outline)?)?;
            add_visual(
                c,
                &clip_host.Children()?,
                &cover.cast()?,
                0.0,
                0.0,
                art_size,
                art_size,
            )?;
            layers.InsertAtTop(&clip_host)?;
        } else {
            let badge_fill = if bounds.light {
                rgba(0, 0, 0, 14)
            } else {
                rgba(255, 255, 255, 18)
            };
            add_rounded_box(
                c,
                layers,
                art_x,
                art_y,
                art_size,
                art_size,
                bounds.px(10.0),
                badge_fill,
                Some(bounds.border),
            )?;
            let note = gfx.glyph_brush(&[(NotchTab::Media.glyph(), 0.85)], bounds.scale, bounds.ink)?;
            add_visual(
                c,
                layers,
                &note.brush.cast()?,
                art_x + (art_size - note.width) / 2.0,
                art_y + (art_size - note.height) / 2.0,
                note.width,
                note.height,
            )?;
        }

        let text_x = art_x + art_size + bounds.px(14.0);
        let avail_w = (pad + card_w - text_x - bounds.px(14.0)).max(bounds.px(60.0));
        let title = gfx.text_brush_fitted(
            track_title(track),
            bounds.scale,
            13.5,
            true,
            bounds.ink,
            avail_w,
        )?;
        let subtitle_text = if !track.artist.trim().is_empty() {
            track.artist.as_str()
        } else {
            track
                .players
                .iter()
                .find(|player| player.id == track.player)
                .map(|player| player.name.as_str())
                .filter(|name| !name.is_empty())
                .unwrap_or("Now Playing")
        };
        let title_y = art_y + bounds.px(8.0);
        add_visual(
            c,
            layers,
            &title.brush.cast()?,
            text_x,
            title_y,
            title.width,
            title.height,
        )?
        .SetOpacity(0.95)?;
        let artist = gfx.text_brush_fitted(
            subtitle_text,
            bounds.scale,
            11.0,
            false,
            bounds.ink,
            avail_w,
        )?;
        add_visual(
            c,
            layers,
            &artist.brush.cast()?,
            text_x,
            title_y + bounds.px(21.0),
            artist.width,
            artist.height,
        )?
        .SetOpacity(0.68)?;

        let center_x = pad + card_w / 2.0;
        let btn_size = bounds.px(34.0);
        let btn_y = card_y + card_h - btn_size - bounds.px(12.0);
        for (control, glyph, enabled, offset) in [
            (MediaControl::Previous, '\u{E892}', track.previous, -48.0),
            (
                MediaControl::PlayPause,
                if track.playing {
                    '\u{E769}'
                } else {
                    '\u{E768}'
                },
                track.toggle,
                0.0,
            ),
            (MediaControl::Next, '\u{E893}', track.next, 48.0),
        ] {
            let x = center_x + bounds.px(offset) - btn_size / 2.0;
            if matches!(control, MediaControl::PlayPause) {
                let pill_fill = if bounds.light {
                    rgba(0, 0, 0, 18)
                } else {
                    rgba(255, 255, 255, 28)
                };
                add_rounded_box(
                    c,
                    layers,
                    x,
                    btn_y,
                    btn_size,
                    btn_size,
                    btn_size / 2.0,
                    pill_fill,
                    Some(bounds.border),
                )?;
            }
            let symbol = gfx.glyph_brush(&[(glyph, 1.0)], bounds.scale, bounds.ink)?;
            add_visual(
                c,
                layers,
                &symbol.brush.cast()?,
                x + (btn_size - symbol.width) / 2.0,
                btn_y + (btn_size - symbol.height) / 2.0,
                symbol.width,
                symbol.height,
            )?
            .SetOpacity(if enabled { 1.0 } else { 0.30 })?;
            if enabled {
                ctx.hits.push(ctx.geometry.hit(
                    x,
                    btn_y,
                    btn_size,
                    btn_size,
                    IslandAction::Media(control),
                ));
            }
        }
        Ok(())
    }
}

struct ClipboardView;

impl NotchView for ClipboardView {
    fn tab(&self) -> NotchTab {
        NotchTab::Clipboard
    }

    fn content_height(&self) -> f32 {
        clipboard::CONTENT_HEIGHT
    }

    fn render(
        &self,
        gfx: &Gfx,
        layers: &VisualCollection,
        ctx: &mut ViewContext<'_>,
    ) -> Result<()> {
        clipboard::draw_tab(
            gfx,
            layers,
            ctx.geometry,
            ctx.bounds,
            ctx.clipboard,
            ctx.clipboard_scroll,
            ctx.copied_index,
            ctx.hits,
        )
    }
}

struct FileShelfView;

impl NotchView for FileShelfView {
    fn tab(&self) -> NotchTab {
        NotchTab::FileShelf
    }

    fn content_height(&self) -> f32 {
        shelf::CONTENT_HEIGHT
    }

    fn render(
        &self,
        gfx: &Gfx,
        layers: &VisualCollection,
        ctx: &mut ViewContext<'_>,
    ) -> Result<()> {
        shelf::draw_tab(
            gfx,
            layers,
            ctx.geometry,
            ctx.bounds,
            ctx.shelf,
            ctx.shelf_scroll,
            ctx.shelf_drag_hovering,
            ctx.hits,
        )
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Shared icon-and-copy card layout for empty states"
)]
fn render_empty_card(
    gfx: &Gfx,
    layers: &VisualCollection,
    bounds: ViewBounds,
    pad: f32,
    card_y: f32,
    card_h: f32,
    glyph: char,
    title: &str,
    hint: &str,
) -> Result<()> {
    let c = &gfx.compositor;
    let badge = bounds.px(34.0);
    let badge_x = pad + bounds.px(16.0);
    let badge_y = card_y + (card_h - badge) / 2.0;
    let badge_fill = if bounds.light {
        rgba(0, 0, 0, 14)
    } else {
        rgba(255, 255, 255, 18)
    };
    add_rounded_box(
        c,
        layers,
        badge_x,
        badge_y,
        badge,
        badge,
        bounds.px(10.0),
        badge_fill,
        None,
    )?;
    let icon = gfx.glyph_brush(&[(glyph, 0.9)], bounds.scale, bounds.ink)?;
    add_visual(
        c,
        layers,
        &icon.brush.cast()?,
        badge_x + (badge - icon.width) / 2.0,
        badge_y + (badge - icon.height) / 2.0,
        icon.width,
        icon.height,
    )?;

    let text_x = badge_x + badge + bounds.px(14.0);
    let title_y = card_y + card_h / 2.0 - bounds.px(18.0);
    add_panel_text(
        gfx,
        layers,
        title,
        text_x,
        title_y,
        bounds.scale,
        13.5,
        true,
        bounds.ink,
        0.94,
    )?;
    add_panel_text(
        gfx,
        layers,
        hint,
        text_x,
        title_y + bounds.px(20.0),
        bounds.scale,
        11.0,
        false,
        bounds.ink,
        0.62,
    )?;
    Ok(())
}

static MEDIA_VIEW: MediaView = MediaView;
static CLIPBOARD_VIEW: ClipboardView = ClipboardView;
static FILE_SHELF_VIEW: FileShelfView = FileShelfView;

pub(super) fn view_for(tab: NotchTab) -> &'static dyn NotchView {
    match tab {
        NotchTab::Media => &MEDIA_VIEW,
        NotchTab::Clipboard => &CLIPBOARD_VIEW,
        NotchTab::FileShelf => &FILE_SHELF_VIEW,
    }
}

pub(super) fn panel_height(tab: NotchTab) -> f32 {
    HEADER_HEIGHT + view_for(tab).content_height()
}

/// Compact centered notch anchor when neither music nor AI usage is active.
pub(super) fn compact_anchor_span(bounds: Span, center: f32, scale: f32) -> Option<Span> {
    let px = |v: f32| (v * scale).round();
    let min_width = px(42.0);
    let width = bounds.width().min(px(COMPACT_ANCHOR_WIDTH));
    if width < min_width {
        return None;
    }
    let left = (center - width / 2.0)
        .clamp(bounds.left, (bounds.right - width).max(bounds.left))
        .round();
    Some(Span {
        left,
        right: left + width,
    })
}

/// Optional compact hub button appended to the right of active music/usage triggers.
pub(super) fn append_hub_span(bounds: Span, existing: Span, scale: f32) -> Option<Span> {
    let px = |v: f32| (v * scale).round();
    let gap = px(6.0);
    let width = px(COMPACT_HUB_WIDTH);
    let left = existing.right + gap;
    let right = left + width;
    (right <= bounds.right).then_some(Span { left, right })
}

/// Compact notch contents when hosting only the idle hub anchor.
pub(super) fn draw_compact_anchor(
    gfx: &Gfx,
    layers: &VisualCollection,
    geometry: IslandGeometry,
    compact_height: f32,
) -> Result<()> {
    let c = &gfx.compositor;
    let icons = [
        (NotchTab::Media.glyph(), 0.72),
        (NotchTab::Clipboard.glyph(), 0.72),
        (NotchTab::FileShelf.glyph(), 0.72),
    ];
    let step = geometry.px(24.0);
    let total = step * (icons.len() as f32 - 1.0);
    let start_x = geometry.width / 2.0 - total / 2.0;
    for (index, icon) in icons.into_iter().enumerate() {
        let brush = gfx.glyph_brush(&[icon], geometry.scale, geometry.ink())?;
        let cx = start_x + step * index as f32;
        add_visual(
            c,
            layers,
            &brush.brush.cast()?,
            cx - brush.width / 2.0,
            (compact_height - brush.height) / 2.0,
            brush.width,
            brush.height,
        )?;
    }
    Ok(())
}

/// Compact single-icon hub trigger rendered next to active music/usage segments.
pub(super) fn draw_compact_hub_button(
    gfx: &Gfx,
    layers: &VisualCollection,
    geometry: IslandGeometry,
    compact_height: f32,
) -> Result<()> {
    let glyph = gfx.glyph_brush(&[('\u{F0E2}', 0.78)], geometry.scale, geometry.ink())?;
    add_visual(
        &gfx.compositor,
        layers,
        &glyph.brush.cast()?,
        (geometry.width - glyph.width) / 2.0,
        (compact_height - glyph.height) / 2.0,
        glyph.width,
        glyph.height,
    )?;
    Ok(())
}

/// Renders the segmented tab bar and the active `NotchView` inside the expanded popup.
#[expect(
    clippy::too_many_arguments,
    reason = "Notch panel coordinates tab bar, media snapshot, clipboard/shelf state and hits"
)]
pub(super) fn draw_panel(
    gfx: &Gfx,
    layers: &VisualCollection,
    geometry: IslandGeometry,
    height: f32,
    active: NotchTab,
    track: Option<&Track>,
    cover: Option<&CompositionSurfaceBrush>,
    clipboard: Option<&clipboard::ClipboardHistory>,
    clipboard_scroll: usize,
    copied_index: Option<usize>,
    shelf: Option<&shelf::FileShelf>,
    shelf_scroll: usize,
    shelf_drag_hovering: bool,
    hits: &mut Vec<IslandHit>,
) -> Result<()> {
    let c = &gfx.compositor;
    let px = |v: f32| geometry.px(v);
    let header_h = px(HEADER_HEIGHT);
    let pad_x = px(14.0);
    let gap = px(6.0);
    let tabs = NotchTab::ALL;
    let avail_w = (geometry.width - pad_x * 2.0 - gap * (tabs.len() as f32 - 1.0)).max(0.0);
    let tab_w = (avail_w / tabs.len() as f32).floor();
    let pill_h = px(28.0);
    let pill_y = ((header_h - pill_h) / 2.0).round();
    let active_fill = if geometry.light {
        rgba(0, 0, 0, 18)
    } else {
        rgba(255, 255, 255, 28)
    };

    for (index, tab) in tabs.into_iter().enumerate() {
        let x = pad_x + (tab_w + gap) * index as f32;
        let selected = tab == active;
        if selected {
            add_rounded_box(
                c,
                layers,
                x,
                pill_y,
                tab_w,
                pill_h,
                px(9.0),
                active_fill,
                Some(geometry.border()),
            )?;
        }
        let icon = gfx.glyph_brush(
            &[(tab.glyph(), if selected { 0.95 } else { 0.65 })],
            geometry.scale,
            geometry.ink(),
        )?;
        let label = gfx.text_brush_sized(
            tab.label(),
            geometry.scale,
            11.5,
            selected,
            geometry.ink(),
        )?;
        let content_w = icon.width + px(6.0) + label.width;
        let start_x = x + ((tab_w - content_w) / 2.0).max(px(6.0));
        add_visual(
            c,
            layers,
            &icon.brush.cast()?,
            start_x,
            pill_y + (pill_h - icon.height) / 2.0,
            icon.width,
            icon.height,
        )?;
        let label_visual = add_visual(
            c,
            layers,
            &label.brush.cast()?,
            start_x + icon.width + px(6.0),
            pill_y + (pill_h - label.height) / 2.0,
            label.width,
            label.height,
        )?;
        if !selected {
            label_visual.SetOpacity(0.68)?;
        }
        hits.push(geometry.hit(x, pill_y, tab_w, pill_h, IslandAction::SelectTab(tab)));
    }

    add_visual(
        c,
        layers,
        &c.CreateColorBrushWithColor(geometry.border())?.cast()?,
        pad_x,
        header_h,
        (geometry.width - pad_x * 2.0).max(0.0),
        px(1.0).max(1.0),
    )?;

    let view = view_for(active);
    debug_assert_eq!(view.tab(), active);
    let mut ctx = ViewContext {
        bounds: ViewBounds {
            width: geometry.width,
            top: header_h + px(2.0),
            height: (height - header_h - px(2.0)).max(0.0),
            scale: geometry.scale,
            light: geometry.light,
            ink: geometry.ink(),
            control_fill: geometry.control_fill(),
            border: geometry.border(),
        },
        geometry,
        track,
        cover,
        clipboard,
        clipboard_scroll,
        copied_index,
        shelf,
        shelf_scroll,
        shelf_drag_hovering,
        hits,
    };
    view.render(gfx, layers, &mut ctx)
}

#[derive(Default)]
pub(super) struct NotchState {
    pub(super) tab: NotchTab,
    pub(super) clipboard_scroll: usize,
    pub(super) copied_index: Option<usize>,
    copied_timer: bool,
    pub(super) shelf_scroll: usize,
    pub(super) shelf_drag_hovering: bool,
    pending_shelf_drag: Option<(usize, f32, f32)>,
    hover_target: Option<Island>,
    hover_timer: bool,
    opened_by_hover_at: Option<Instant>,
    popup_host: Option<ContainerVisual>,
    collapse_epoch: usize,
    collapse_animation: Option<ExitAnimation>,
    pub(super) collapsing: bool,
    collapse_timer: bool,
}

impl NotchState {
    pub(super) fn clear_popup_host(&mut self) {
        self.popup_host = None;
    }

    #[cfg(test)]
    pub(super) fn timers_idle(&self) -> bool {
        !self.hover_timer && !self.collapse_timer && !self.copied_timer && !self.collapsing
    }
}

fn track_leave(hwnd: HWND) {
    let mut track = TRACKMOUSEEVENT {
        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    // SAFETY: `track` describes this live MenuBar window.
    let _ = unsafe { TrackMouseEvent(&mut track) };
}

fn kill_timer_flag(hwnd: HWND, id: usize, armed: &mut bool) {
    if *armed {
        // SAFETY: Cancelling a timer owned by this live window.
        unsafe {
            let _ = KillTimer(Some(hwnd), id);
        }
        *armed = false;
    }
}

fn start_popup_expand(
    gfx: &Gfx,
    host: &ContainerVisual,
    center_x: f32,
    anchor_y: f32,
    scale: f32,
) -> Result<()> {
    let c = &gfx.compositor;
    let lift = -(8.0 * scale).round();
    host.SetCenterPoint(Vector3::new(center_x, anchor_y, 0.0))?;
    host.SetScale(Vector3::new(0.94, 0.84, 1.0))?;
    host.SetOffset(Vector3::new(0.0, lift, 0.0))?;
    host.SetOpacity(0.0)?;

    let ease = c.CreateCubicBezierEasingFunction(Vector2::new(0.2, 0.9), Vector2::new(0.2, 1.0))?;
    let duration = TimeSpan {
        Duration: i64::from(EXPAND_MS) * 10_000,
    };

    let scale_anim = c.CreateVector3KeyFrameAnimation()?;
    scale_anim.SetDuration(duration)?;
    scale_anim.InsertExpressionKeyFrame(0.0, h!("this.StartingValue"))?;
    scale_anim.InsertKeyFrameWithEasingFunction(1.0, Vector3::new(1.0, 1.0, 1.0), &ease)?;

    let offset_anim = c.CreateScalarKeyFrameAnimation()?;
    offset_anim.SetDuration(duration)?;
    offset_anim.InsertExpressionKeyFrame(0.0, h!("this.StartingValue"))?;
    offset_anim.InsertKeyFrameWithEasingFunction(1.0, 0.0, &ease)?;

    let fade = c.CreateScalarKeyFrameAnimation()?;
    fade.SetDuration(duration)?;
    fade.InsertExpressionKeyFrame(0.0, h!("this.StartingValue"))?;
    fade.InsertKeyFrameWithEasingFunction(1.0, 1.0, &ease)?;

    host.StartAnimation(h!("Scale"), &scale_anim)?;
    host.StartAnimation(h!("Offset.Y"), &offset_anim)?;
    host.StartAnimation(h!("Opacity"), &fade)?;
    Ok(())
}

fn start_popup_collapse(
    gfx: &Gfx,
    host: &ContainerVisual,
    hwnd: HWND,
    epoch: usize,
    scale: f32,
) -> Result<ExitAnimation> {
    let c = &gfx.compositor;
    let lift = -(8.0 * scale).round();
    let ease = c.CreateCubicBezierEasingFunction(Vector2::new(0.4, 0.0), Vector2::new(1.0, 1.0))?;
    let duration = TimeSpan {
        Duration: i64::from(COLLAPSE_MS) * 10_000,
    };

    let scale_anim = c.CreateVector3KeyFrameAnimation()?;
    scale_anim.SetDuration(duration)?;
    scale_anim.InsertExpressionKeyFrame(0.0, h!("this.StartingValue"))?;
    scale_anim.InsertKeyFrameWithEasingFunction(1.0, Vector3::new(0.94, 0.84, 1.0), &ease)?;

    let offset_anim = c.CreateScalarKeyFrameAnimation()?;
    offset_anim.SetDuration(duration)?;
    offset_anim.InsertExpressionKeyFrame(0.0, h!("this.StartingValue"))?;
    offset_anim.InsertKeyFrameWithEasingFunction(1.0, lift, &ease)?;

    let fade = c.CreateScalarKeyFrameAnimation()?;
    fade.SetDuration(duration)?;
    fade.InsertExpressionKeyFrame(0.0, h!("this.StartingValue"))?;
    fade.InsertKeyFrameWithEasingFunction(1.0, 0.0, &ease)?;

    let batch = c.CreateScopedBatch(CompositionBatchTypes::Animation)?;
    let started = (|| -> Result<()> {
        host.StartAnimation(h!("Scale"), &scale_anim)?;
        host.StartAnimation(h!("Offset.Y"), &offset_anim)?;
        host.StartAnimation(h!("Opacity"), &fade)?;
        Ok(())
    })();
    let window = hwnd.0 as isize;
    let completed = batch.Completed(&TypedEventHandler::new(move |_, _| {
        // SAFETY: Only scalar epoch state is posted back to the UI thread.
        unsafe {
            let _ = PostMessageW(
                Some(HWND(window as *mut _)),
                COLLAPSE_DONE,
                WPARAM(epoch),
                LPARAM(0),
            );
        }
        Ok(())
    }));
    let ended = batch.End();
    started?;
    ended?;
    let completed = completed?;
    Ok(ExitAnimation { batch, completed })
}

impl MenuBar {
    pub(super) fn notch_cancel_hover(&mut self) {
        self.notch.hover_target = None;
        kill_timer_flag(self.hwnd, HOVER_TIMER, &mut self.notch.hover_timer);
    }

    pub(super) fn notch_cancel_collapse(&mut self) {
        self.notch.collapse_epoch = self.notch.collapse_epoch.wrapping_add(1);
        self.notch.collapsing = false;
        self.notch.collapse_animation = None;
        kill_timer_flag(self.hwnd, COLLAPSE_TIMER, &mut self.notch.collapse_timer);
    }

    pub(super) fn notch_cancel_copied_feedback(&mut self) {
        self.notch.copied_index = None;
        kill_timer_flag(
            self.hwnd,
            clipboard::FEEDBACK_TIMER,
            &mut self.notch.copied_timer,
        );
    }

    pub(super) fn notch_cleanup(&mut self) {
        self.notch_cancel_hover();
        self.notch_cancel_collapse();
        self.notch_cancel_copied_feedback();
        self.notch.shelf_drag_hovering = false;
        self.notch.pending_shelf_drag = None;
        self.notch.popup_host = None;
        self.notch.opened_by_hover_at = None;
    }

    fn point_hits_notch_drop_zone(&self, screen_x: i32, screen_y: i32) -> bool {
        let lx = (screen_x - self.bounds.left) as f32;
        let in_triggers = self.triggers_span.width() > 0.0
            && lx >= self.triggers_span.left
            && lx < self.triggers_span.right
            && screen_y >= self.bounds.top
            && screen_y < self.bounds.bottom;
        let zones = hit_zones(self.hwnd.0 as isize);
        let in_panel = self.panel_span.width() > 0.0
            && lx >= self.panel_span.left
            && lx < self.panel_span.right
            && screen_y >= self.bounds.bottom
            && screen_y < zones.panel_bottom;
        in_triggers || in_panel
    }

    /// OLE `DragEnter` / `DragOver` with `CF_HDROP`: expands the notch directly to
    /// the File Shelf tab when files enter the notch or panel zone.
    pub fn shelf_drag_over(&mut self, gfx: &Gfx, x: i32, y: i32) -> Result<DROPEFFECT> {
        if !self.point_hits_notch_drop_zone(x, y) {
            if self.notch.shelf_drag_hovering {
                self.notch.shelf_drag_hovering = false;
                self.refresh(gfx)?;
            }
            return Ok(DROPEFFECT_NONE);
        }
        self.notch_cancel_hover();
        self.notch_cancel_collapse();
        self.notch.shelf_drag_hovering = true;
        self.notch.tab = NotchTab::FileShelf;
        self.panel = Some(Island::Notch(NotchTab::FileShelf));
        self.refresh(gfx)?;
        Ok(DROPEFFECT_COPY)
    }

    pub fn shelf_drag_leave(&mut self, gfx: &Gfx) -> Result<()> {
        if self.notch.shelf_drag_hovering {
            self.notch.shelf_drag_hovering = false;
            self.refresh(gfx)?;
        }
        Ok(())
    }

    pub fn shelf_drop(
        &mut self,
        gfx: &Gfx,
        files: Vec<String>,
        x: i32,
        y: i32,
    ) -> Result<DROPEFFECT> {
        self.notch.shelf_drag_hovering = false;
        if !self.point_hits_notch_drop_zone(x, y) {
            self.refresh(gfx)?;
            return Ok(DROPEFFECT_NONE);
        }
        if let Some(shelf) = &mut self.shelf {
            shelf.add_paths(files);
            self.notch.shelf_scroll = self.notch.shelf_scroll.min(shelf.max_scroll());
        }
        self.notch_cancel_collapse();
        self.notch.tab = NotchTab::FileShelf;
        self.panel = Some(Island::Notch(NotchTab::FileShelf));
        track_leave(self.hwnd);
        self.refresh(gfx)?;
        Ok(DROPEFFECT_COPY)
    }

    pub(super) fn notch_remove_shelf(&mut self, gfx: &Gfx, index: usize) -> Result<()> {
        if let Some(shelf) = &mut self.shelf
            && shelf.remove(index)
        {
            self.notch.shelf_scroll = self.notch.shelf_scroll.min(shelf.max_scroll());
            self.refresh(gfx)?;
        }
        Ok(())
    }

    pub(super) fn notch_clear_shelf(&mut self, gfx: &Gfx) -> Result<()> {
        if let Some(shelf) = &mut self.shelf
            && shelf.clear()
        {
            self.notch.shelf_scroll = 0;
            self.refresh(gfx)?;
        }
        Ok(())
    }

    pub(super) fn scroll_shelf_at(
        &mut self,
        gfx: &Gfx,
        point: POINT,
        delta: i16,
    ) -> Result<bool> {
        if self.panel != Some(Island::Notch(NotchTab::FileShelf))
            || !self.visible
            || (self.auto_hide && !self.revealed)
            || delta == 0
        {
            return Ok(false);
        }
        let x = (point.x - self.bounds.left) as f32;
        let zones = hit_zones(self.hwnd.0 as isize);
        let in_panel = x >= self.panel_span.left
            && x < self.panel_span.right
            && point.y >= self.bounds.bottom
            && point.y < zones.panel_bottom;
        if !in_panel {
            return Ok(false);
        }
        let max_scroll = self
            .shelf
            .as_ref()
            .map_or(0, shelf::FileShelf::max_scroll);
        if max_scroll == 0 {
            return Ok(false);
        }
        let next = if delta < 0 {
            (self.notch.shelf_scroll + 1).min(max_scroll)
        } else {
            self.notch.shelf_scroll.saturating_sub(1)
        };
        if next != self.notch.shelf_scroll {
            self.notch.shelf_scroll = next;
            self.refresh(gfx)?;
        }
        Ok(true)
    }

    pub fn press_shelf(&mut self, x: f32, y: f32) -> bool {
        self.notch.pending_shelf_drag = None;
        let Some(index) = self.island_hits.iter().find_map(|hit| match hit.action {
            IslandAction::ShelfDrag(index) if hit.at(x, y) => Some(index),
            _ => None,
        }) else {
            return false;
        };
        self.notch.pending_shelf_drag = Some((index, x, y));
        true
    }

    pub fn cancel_shelf_drag(&mut self) {
        self.notch.pending_shelf_drag = None;
    }

    pub(super) fn shelf_dragging(&self) -> bool {
        self.notch.pending_shelf_drag.is_some() || self.notch.shelf_drag_hovering
    }

    /// Returns a staged file path once the user drags past `DRAG_THRESHOLD_PX` so
    /// the caller can run `DoDragDrop` outside the `App` borrow.
    pub fn take_shelf_drag_out(&mut self, x: f32, y: f32) -> Option<PathBuf> {
        let (index, ox, oy) = self.notch.pending_shelf_drag?;
        if !super::primary_button_pressed() {
            self.notch.pending_shelf_drag = None;
            return None;
        }
        let scale = self.look.as_ref().map_or(1.0, |look| look.scale);
        if (x - ox).hypot(y - oy) < shelf::DRAG_THRESHOLD_PX * scale {
            return None;
        }
        self.notch.pending_shelf_drag = None;
        self.shelf
            .as_ref()
            .and_then(|shelf| shelf.get(index))
            .map(|item| item.path.clone())
    }

    /// Handled on `WM_CLIPBOARDUPDATE` (primary bar only). Updates the in-memory
    /// ring buffer without redrawing unless the Clipboard tab is currently open.
    pub fn clipboard_changed(&mut self, gfx: &Gfx) -> Result<()> {
        let Some(history) = &mut self.clipboard else {
            return Ok(());
        };
        if !history.capture_from_os(self.hwnd) {
            return Ok(());
        }
        let max_scroll = history.max_scroll();
        self.notch.clipboard_scroll = self.notch.clipboard_scroll.min(max_scroll);
        if self.panel == Some(Island::Notch(NotchTab::Clipboard)) {
            self.notch_cancel_copied_feedback();
            self.refresh(gfx)?;
        } else {
            self.sync_mirrors(gfx);
        }
        Ok(())
    }

    /// Copies the clicked clipboard history item back to Windows and flashes a
    /// brief confirmation badge via a one-shot timer.
    pub(super) fn notch_copy_clipboard(&mut self, gfx: &Gfx, index: usize) -> Result<()> {
        let Some(history) = &mut self.clipboard else {
            return Ok(());
        };
        if !history.copy_to_os(self.hwnd, index) {
            return Ok(());
        }
        self.notch.copied_index = Some(index);
        // SAFETY: One-shot timer for the brief "Copied" badge; cancelled on tick/close.
        self.notch.copied_timer = unsafe {
            SetTimer(
                Some(self.hwnd),
                clipboard::FEEDBACK_TIMER,
                clipboard::FEEDBACK_MS,
                None,
            ) != 0
        };
        self.refresh(gfx)
    }

    /// Clears the temporary "Copied" confirmation badge after `FEEDBACK_MS`.
    pub fn clipboard_feedback_tick(&mut self, gfx: &Gfx) -> Result<()> {
        let had_badge = self.notch.copied_index.is_some();
        self.notch_cancel_copied_feedback();
        if had_badge && self.panel == Some(Island::Notch(NotchTab::Clipboard)) {
            self.refresh(gfx)?;
        }
        Ok(())
    }

    /// Scrolls the Clipboard history list with the mouse wheel when visible.
    pub(super) fn scroll_clipboard_at(
        &mut self,
        gfx: &Gfx,
        point: POINT,
        delta: i16,
    ) -> Result<bool> {
        if self.panel != Some(Island::Notch(NotchTab::Clipboard))
            || !self.visible
            || (self.auto_hide && !self.revealed)
            || delta == 0
        {
            return Ok(false);
        }
        let x = (point.x - self.bounds.left) as f32;
        let zones = hit_zones(self.hwnd.0 as isize);
        let in_panel = x >= self.panel_span.left
            && x < self.panel_span.right
            && point.y >= self.bounds.bottom
            && point.y < zones.panel_bottom;
        if !in_panel {
            return Ok(false);
        }
        let max_scroll = self
            .clipboard
            .as_ref()
            .map_or(0, clipboard::ClipboardHistory::max_scroll);
        if max_scroll == 0 {
            return Ok(false);
        }
        let next = if delta < 0 {
            (self.notch.clipboard_scroll + 1).min(max_scroll)
        } else {
            self.notch.clipboard_scroll.saturating_sub(1)
        };
        if next != self.notch.clipboard_scroll {
            self.notch.clipboard_scroll = next;
            self.refresh(gfx)?;
        }
        Ok(true)
    }

    /// Creates a GPU-animatable host for the expanded popup and runs the expand
    /// animation when transitioning from closed to open.
    pub(super) fn attach_popup_host(
        &mut self,
        gfx: &Gfx,
        layers: &VisualCollection,
        size: Vector2,
        anchor: Vector2,
        scale: f32,
        animate: bool,
    ) -> Result<VisualCollection> {
        let host = gfx.compositor.CreateContainerVisual()?;
        host.SetSize(size)?;
        host.SetCenterPoint(Vector3::new(anchor.X, anchor.Y, 0.0))?;
        layers.InsertAtTop(&host)?;
        if animate
            && self.visible
            && system::animations_enabled()
            && let Err(error) = start_popup_expand(gfx, &host, anchor.X, anchor.Y, scale)
        {
            muelle_shell::log::line(&format!("animación de apertura del notch: {error:#}"));
            let _ = host.SetScale(Vector3::new(1.0, 1.0, 1.0));
            let _ = host.SetOffset(Vector3::new(0.0, 0.0, 0.0));
            let _ = host.SetOpacity(1.0);
        }
        let children = host.Children()?;
        self.notch.popup_host = Some(host);
        Ok(children)
    }

    fn compact_trigger_at(&self, x: f32, y: f32) -> Option<Island> {
        let bar_height = (self.bounds.bottom - self.bounds.top) as f32;
        if y < 0.0 || y >= bar_height {
            return None;
        }
        self.island_hits.iter().find_map(|hit| match hit.action {
            IslandAction::Toggle(kind) if hit.at(x, y) => Some(kind),
            _ => None,
        })
    }

    /// Tracks pointer dwell over a compact notch trigger to open it smoothly on hover.
    pub(super) fn notch_track_hover(&mut self, x: f32, y: f32) {
        if self.panel.is_some() || self.volume_drag.is_some() || self.seeking() {
            self.notch_cancel_hover();
            return;
        }
        let Some(target) = self.compact_trigger_at(x, y) else {
            self.notch_cancel_hover();
            return;
        };
        track_leave(self.hwnd);
        if self.notch.hover_target == Some(target) && self.notch.hover_timer {
            return;
        }
        self.notch.hover_target = Some(target);
        // SAFETY: One-shot hover dwell timer on this live window; cancelled in tick/leave.
        let armed = unsafe {
            SetTimer(Some(self.hwnd), HOVER_TIMER, HOVER_OPEN_DELAY_MS, None) != 0
        };
        self.notch.hover_timer = armed;
    }

    /// Fires once after `HOVER_OPEN_DELAY_MS` when the pointer rests on the notch.
    pub fn notch_hover_tick(&mut self, gfx: &Gfx) -> Result<()> {
        let target = self.notch.hover_target.take();
        kill_timer_flag(self.hwnd, HOVER_TIMER, &mut self.notch.hover_timer);
        let Some(target) = target else {
            return Ok(());
        };
        let mut point = POINT::default();
        // SAFETY: Read-only cursor query in the same DPI context as `bounds`.
        unsafe { GetCursorPos(&mut point)? };
        self.notch_hover_commit(gfx, target, point)
    }

    fn notch_hover_commit(&mut self, gfx: &Gfx, target: Island, point: POINT) -> Result<()> {
        if self.panel.is_some() || !self.visible || (self.auto_hide && !self.revealed) {
            return Ok(());
        }
        let x = (point.x - self.bounds.left) as f32;
        let y = (point.y - self.bounds.top) as f32;
        if self.compact_trigger_at(x, y) != Some(target) {
            return Ok(());
        }
        self.notch_cancel_collapse();
        self.panel = Some(target);
        self.notch.opened_by_hover_at = Some(Instant::now());
        track_leave(self.hwnd);
        self.refresh(gfx)
    }

    /// Handles a click on a compact notch/island trigger. Returns `true` when the
    /// caller should refresh immediately (panel opened or switched).
    pub(super) fn notch_toggle_click(&mut self, gfx: &Gfx, clicked: Island) -> Result<bool> {
        self.notch_cancel_hover();
        match super::toggle_panel(self.panel, clicked) {
            None => {
                // Avoid immediately collapsing a panel that hover just opened.
                if self
                    .notch
                    .opened_by_hover_at
                    .take()
                    .is_some_and(|at| at.elapsed() < Duration::from_millis(HOVER_CLICK_GUARD_MS))
                {
                    return Ok(false);
                }
                self.dismiss_island(gfx)?;
                Ok(false)
            }
            Some(next) => {
                self.notch_cancel_collapse();
                self.notch.opened_by_hover_at = None;
                self.panel = Some(next);
                track_leave(self.hwnd);
                Ok(true)
            }
        }
    }

    pub(super) fn notch_select_tab(&mut self, gfx: &Gfx, tab: NotchTab) -> Result<()> {
        self.notch_cancel_hover();
        self.notch_cancel_collapse();
        if tab != NotchTab::Clipboard {
            self.notch_cancel_copied_feedback();
        }
        self.notch.opened_by_hover_at = None;
        self.notch.tab = tab;
        self.panel = Some(Island::Notch(tab));
        self.refresh(gfx)
    }

    /// Starts the GPU collapse transition if the bar is visible and animations are enabled.
    /// Returns `true` when collapse is running asynchronously and the caller should skip
    /// immediate `refresh`.
    pub(super) fn notch_start_collapse(&mut self, gfx: &Gfx) -> Result<bool> {
        self.notch_cancel_hover();
        self.notch_cancel_copied_feedback();
        self.notch.opened_by_hover_at = None;
        if !self.visible || !system::animations_enabled() {
            self.notch_cancel_collapse();
            self.notch.popup_host = None;
            return Ok(false);
        }
        let Some(host) = self.notch.popup_host.clone() else {
            return Ok(false);
        };
        let scale = self.look.as_ref().map_or(1.0, |look| look.scale);
        self.notch.collapse_epoch = self.notch.collapse_epoch.wrapping_add(1);
        let epoch = self.notch.collapse_epoch;
        match start_popup_collapse(gfx, &host, self.hwnd, epoch, scale) {
            Ok(anim) => {
                self.notch.collapse_animation = Some(anim);
                self.notch.collapsing = true;
                // SAFETY: Fallback one-shot timer in case compositor completion is missed.
                self.notch.collapse_timer = unsafe {
                    SetTimer(
                        Some(self.hwnd),
                        COLLAPSE_TIMER,
                        COLLAPSE_FALLBACK_MS,
                        None,
                    ) != 0
                };
                // Immediately release hit zones, mouse hook, progress timer and pointer timer
                // so clicks pass through and no polling runs while the GPU finishes fading out.
                let mut zones = hit_zones(self.hwnd.0 as isize);
                zones.panel = (0, 0);
                zones.panel_bottom = zones.bar_bottom;
                zones.speaker = (0, 0);
                set_hit_zones(self.hwnd.0 as isize, Some(zones));
                self.panel_span = Span::default();
                self.sync_progress_watch();
                self.release_music_if_hidden();
                self.sync_outside_click_hook()?;
                if !self.auto_hide {
                    // SAFETY: Stop pointer polling as soon as the panel begins closing.
                    unsafe {
                        let _ = KillTimer(Some(self.hwnd), super::POINTER_TIMER);
                    }
                }
                Ok(true)
            }
            Err(error) => {
                muelle_shell::log::line(&format!("animación de cierre del notch: {error:#}"));
                self.notch_cancel_collapse();
                self.notch.popup_host = None;
                Ok(false)
            }
        }
    }

    pub fn finish_notch_collapse(
        &mut self,
        gfx: &Gfx,
        completed_epoch: Option<usize>,
    ) -> Result<()> {
        if completed_epoch.is_some_and(|epoch| epoch != self.notch.collapse_epoch) {
            return Ok(());
        }
        if !self.notch.collapsing {
            kill_timer_flag(self.hwnd, COLLAPSE_TIMER, &mut self.notch.collapse_timer);
            return Ok(());
        }
        self.notch_cancel_collapse();
        self.notch.popup_host = None;
        self.refresh(gfx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notch_tabs_have_distinct_views_and_positive_heights() {
        for tab in NotchTab::ALL {
            let view = view_for(tab);
            assert_eq!(view.tab(), tab);
            assert!(panel_height(tab) > HEADER_HEIGHT);
            assert!(!tab.label().is_empty());
        }
    }

    #[test]
    fn compact_anchor_centers_and_respects_narrow_bounds() {
        let wide = Span {
            left: 200.0,
            right: 1400.0,
        };
        let Some(anchor) = compact_anchor_span(wide, 960.0, 1.0) else {
            panic!("anchor should fit in wide bar");
        };
        assert_eq!(anchor.width(), COMPACT_ANCHOR_WIDTH);
        assert_eq!((anchor.left + anchor.right) / 2.0, 960.0);

        let cramped = Span {
            left: 200.0,
            right: 230.0,
        };
        assert!(compact_anchor_span(cramped, 215.0, 1.0).is_none());
    }

    #[test]
    fn hub_span_appends_only_when_room_remains() {
        let bounds = Span {
            left: 100.0,
            right: 600.0,
        };
        let existing = Span {
            left: 250.0,
            right: 450.0,
        };
        let Some(hub) = append_hub_span(bounds, existing, 1.0) else {
            panic!("hub should fit beside trigger");
        };
        assert!(hub.left > existing.right && hub.right <= bounds.right);

        let tight = Span {
            left: 250.0,
            right: 585.0,
        };
        assert!(append_hub_span(bounds, tight, 1.0).is_none());
    }

    #[test]
    #[ignore = "Requires Windows desktop composition; keeps the bar hidden"]
    fn native_notch_expands_switches_tabs_and_returns_idle_on_collapse() -> Result<()> {
        use anyhow::Context;
        use windows::Win32::System::WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
        };

        // SAFETY: Initializes the test thread's WinRT dispatcher queue.
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_STA,
            })?
        };
        let gfx = Gfx::new()?;
        let mut bar = MenuBar::create(&gfx, false, false, false, super::super::MenuBarWidgets::default())?;
        bar.set_visible(false)?;
        let mut look = bar.look.clone().context("initial look")?;
        look.track = None;
        look.usage_enabled = false;
        bar.apply_look(&gfx, look)?;

        // Idle compact notch anchor is present even without music or AI usage.
        assert!(bar.triggers_span.width() > 0.0);
        assert!(bar.panel.is_none());
        assert!(bar.notch.timers_idle());
        let trigger_x = (bar.triggers_span.left + bar.triggers_span.right) / 2.0;
        let trigger_y = ((bar.bounds.bottom - bar.bounds.top) as f32) / 2.0;
        let bar_height = bar.bounds.bottom - bar.bounds.top;
        assert_eq!(bar.visual_height, bar_height);

        // Hovering arms the one-shot dwell timer; leaving cancels it back to idle.
        bar.notch_track_hover(trigger_x, trigger_y);
        assert!(bar.notch.hover_timer);
        bar.notch_track_hover(0.0, trigger_y);
        assert!(bar.notch.timers_idle());

        // Clicking expands the notch to Media and exposes all three tab hits.
        bar.click(&gfx, trigger_x, trigger_y)?;
        assert_eq!(bar.panel, Some(Island::Notch(NotchTab::Media)));
        assert!(bar.panel_span.width() > 0.0);
        assert!(bar.visual_height > bar_height);
        for tab in NotchTab::ALL {
            assert!(
                bar.island_hits
                    .iter()
                    .any(|hit| matches!(hit.action, IslandAction::SelectTab(t) if t == tab)),
                "missing tab hit for {tab:?}"
            );
        }

        // Switching tabs updates the expanded view in place.
        for target in [NotchTab::Clipboard, NotchTab::FileShelf, NotchTab::Media] {
            let (left, top, right, bottom) = bar
                .island_hits
                .iter()
                .find(|hit| matches!(hit.action, IslandAction::SelectTab(t) if t == target))
                .context("missing tab hit")?
                .bounds;
            bar.click(&gfx, (left + right) / 2.0, (top + bottom) / 2.0)?;
            assert_eq!(bar.panel, Some(Island::Notch(target)));
        }

        // Collapsing shrinks visual_height and leaves zero timers/hooks active (~0% idle CPU).
        bar.dismiss_island(&gfx)?;
        assert!(bar.panel.is_none());
        assert_eq!(bar.panel_span.width(), 0.0);
        assert_eq!(bar.visual_height, bar_height);
        assert!(bar.outside_click_hook.is_none());
        assert!(!bar.progress_timer);
        assert!(bar.notch.timers_idle());
        Ok(())
    }

    #[test]
    #[ignore = "Requires Windows desktop composition; keeps the bar hidden and never touches OS clipboard"]
    fn native_media_and_clipboard_tabs_render_controls_and_rows() -> Result<()> {
        use anyhow::Context;
        use windows::Win32::System::WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
        };

        // SAFETY: Initializes the test thread's WinRT dispatcher queue.
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_STA,
            })?
        };
        let gfx = Gfx::new()?;
        let mut bar = MenuBar::create(
            &gfx,
            false,
            false,
            false,
            super::super::MenuBarWidgets::default(),
        )?;
        bar.set_visible(false)?;

        // Seed synthetic clipboard history without reading/writing the OS clipboard.
        if let Some(history) = &mut bar.clipboard {
            for i in 1..=7 {
                history.push(&format!("snippet {i}"));
            }
        }

        // Open Media tab with a synthetic SMTC track (title, artist, artwork, controls).
        let mut look = bar.look.clone().context("initial look")?;
        look.track = Some(Track::test_fixture());
        look.panel = Some(Island::Notch(NotchTab::Media));
        bar.panel = look.panel;
        bar.apply_look(&gfx, look.clone())?;

        assert!(bar.cover.is_some());
        for expected in [
            MediaControl::Previous,
            MediaControl::PlayPause,
            MediaControl::Next,
        ] {
            assert!(bar.island_hits.iter().any(|hit| matches!(
                hit.action,
                IslandAction::Media(control)
                    if std::mem::discriminant(&control) == std::mem::discriminant(&expected)
            )));
        }

        // Switch to Clipboard tab and verify visible rows + scroll offset.
        look.panel = Some(Island::Notch(NotchTab::Clipboard));
        bar.panel = look.panel;
        bar.notch.clipboard_scroll = 0;
        look.clipboard_view = bar.clipboard_view_key();
        bar.apply_look(&gfx, look.clone())?;
        let visible_rows: Vec<usize> = bar
            .island_hits
            .iter()
            .filter_map(|hit| match hit.action {
                IslandAction::CopyClipboard(idx) => Some(idx),
                _ => None,
            })
            .collect();
        assert_eq!(visible_rows, vec![0, 1, 2, 3, 4]);

        bar.notch.clipboard_scroll = 2;
        look.clipboard_view = bar.clipboard_view_key();
        bar.apply_look(&gfx, look)?;
        let scrolled_rows: Vec<usize> = bar
            .island_hits
            .iter()
            .filter_map(|hit| match hit.action {
                IslandAction::CopyClipboard(idx) => Some(idx),
                _ => None,
            })
            .collect();
        assert_eq!(scrolled_rows, vec![2, 3, 4, 5, 6]);

        bar.dismiss_island(&gfx)?;
        assert!(bar.notch.timers_idle());
        Ok(())
    }

    #[test]
    #[ignore = "Requires Windows desktop composition; hidden bar, synthetic paths only"]
    fn native_file_shelf_drag_in_remove_clear_and_idle() -> Result<()> {
        use anyhow::Context;
        use windows::Win32::System::WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
        };

        // SAFETY: Initializes the test thread's WinRT dispatcher queue.
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_STA,
            })?
        };
        let gfx = Gfx::new()?;
        let mut bar = MenuBar::create(
            &gfx,
            false,
            false,
            false,
            super::super::MenuBarWidgets::default(),
        )?;
        bar.set_visible(false)?;

        let drop_x = bar.bounds.left + ((bar.triggers_span.left + bar.triggers_span.right) / 2.0) as i32;
        let drop_y = bar.bounds.top + ((bar.bounds.bottom - bar.bounds.top) / 2);

        // Dragging over the collapsed notch expands directly to the File Shelf tab.
        assert_eq!(bar.shelf_drag_over(&gfx, drop_x, drop_y)?, DROPEFFECT_COPY);
        assert_eq!(bar.panel, Some(Island::Notch(NotchTab::FileShelf)));
        assert!(bar.notch.shelf_drag_hovering);

        // Dropping adds deduplicated paths and builds drag + remove + clear hit zones.
        assert_eq!(
            bar.shelf_drop(
                &gfx,
                vec![
                    r"C:\Temp\alpha.txt".to_owned(),
                    r"C:\Temp\beta.png".to_owned(),
                    r"c:\temp\ALPHA.TXT".to_owned(),
                ],
                drop_x,
                drop_y,
            )?,
            DROPEFFECT_COPY
        );
        assert!(!bar.notch.shelf_drag_hovering);
        assert_eq!(bar.shelf.as_ref().map(|s| s.items().len()), Some(2));
        assert!(
            bar.island_hits
                .iter()
                .any(|h| matches!(h.action, IslandAction::ShelfDrag(0)))
        );
        assert!(
            bar.island_hits
                .iter()
                .any(|h| matches!(h.action, IslandAction::RemoveShelf(0)))
        );

        // Remove first item via click on its 'x' hit.
        let (left, top, right, bottom) = bar
            .island_hits
            .iter()
            .find(|h| matches!(h.action, IslandAction::RemoveShelf(0)))
            .context("missing remove hit")?
            .bounds;
        bar.click(&gfx, (left + right) / 2.0, (top + bottom) / 2.0)?;
        assert_eq!(bar.shelf.as_ref().map(|s| s.items().len()), Some(1));

        // Clear remaining items via click on Clear button.
        let (left, top, right, bottom) = bar
            .island_hits
            .iter()
            .find(|h| matches!(h.action, IslandAction::ClearShelf))
            .context("missing clear hit")?
            .bounds;
        bar.click(&gfx, (left + right) / 2.0, (top + bottom) / 2.0)?;
        assert_eq!(bar.shelf.as_ref().map(|s| s.items().len()), Some(0));

        bar.dismiss_island(&gfx)?;
        assert!(bar.panel.is_none());
        assert!(bar.notch.timers_idle());
        Ok(())
    }
}
