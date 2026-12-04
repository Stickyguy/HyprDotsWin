//! Event-driven plain-text clipboard history backed by `WM_CLIPBOARDUPDATE`.
//! Zero polling: Windows notifies the primary `MenuBar` window only when the
//! clipboard changes, and nothing redraws unless the Clipboard tab is open.

use std::collections::VecDeque;

use anyhow::Result;
use windows::Win32::{
    Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND},
    System::{
        DataExchange::{
            AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
            IsClipboardFormatAvailable, OpenClipboard, RemoveClipboardFormatListener,
            SetClipboardData,
        },
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
        Ole::CF_UNICODETEXT,
    },
};
use windows::core::Interface;

use super::{
    Gfx, IslandAction, IslandGeometry, IslandHit, add_panel_text, add_panel_text_right,
    add_rounded_box, add_visual, notch::ViewBounds, rgba,
};

pub(super) const MAX_ENTRIES: usize = 20;
/// Cap each stored snippet to protect the < 40 MB RAM budget.
pub(super) const MAX_ENTRY_CHARS: usize = 4096;
pub(super) const VISIBLE_ROWS: usize = 5;
const TOP_PAD: f32 = 10.0;
const ROW_HEIGHT: f32 = 32.0;
const ROW_GAP: f32 = 6.0;
const FOOTER_HEIGHT: f32 = 18.0;
const BOTTOM_PAD: f32 = 14.0;
/// Exact sum of top pad, 5 rows + gaps, footer and bottom radius clearance.
pub(super) const CONTENT_HEIGHT: f32 =
    TOP_PAD + VISIBLE_ROWS as f32 * ROW_HEIGHT + (VISIBLE_ROWS - 1) as f32 * ROW_GAP
        + FOOTER_HEIGHT
        + BOTTOM_PAD;
pub(super) const FEEDBACK_TIMER: usize = 10;
pub(super) const FEEDBACK_MS: u32 = 1_100;
pub(super) const WM_CLIPBOARDUPDATE: u32 = 0x031D;

const PREVIEW_MAX_CHARS: usize = 120;

/// In-memory circular plain-text clipboard history (newest first).
pub(super) struct ClipboardHistory {
    entries: VecDeque<String>,
    revision: u64,
    ignore_echo: Option<String>,
    listener_hwnd: Option<HWND>,
}

impl Default for ClipboardHistory {
    fn default() -> Self {
        Self {
            entries: VecDeque::with_capacity(MAX_ENTRIES),
            revision: 0,
            ignore_echo: None,
            listener_hwnd: None,
        }
    }
}

impl ClipboardHistory {
    /// Registers `AddClipboardFormatListener` on `hwnd` (primary bar only).
    pub(super) fn listen(hwnd: HWND) -> Self {
        let mut history = Self::default();
        // SAFETY: `hwnd` is our live persistent MenuBar window; unregistered in Drop.
        match unsafe { AddClipboardFormatListener(hwnd) } {
            Ok(()) => history.listener_hwnd = Some(hwnd),
            Err(error) => {
                muelle_shell::log::line(&format!(
                    "no se pudo registrar AddClipboardFormatListener: {error:#}"
                ));
            }
        }
        history
    }

    pub(super) fn push(&mut self, raw: &str) -> bool {
        if raw.trim().is_empty() {
            return false;
        }
        let normalized = truncate_chars(raw, MAX_ENTRY_CHARS);
        if self.ignore_echo.as_deref() == Some(normalized.as_str()) {
            self.ignore_echo = None;
            return false;
        }
        self.ignore_echo = None;
        if self.entries.front().map(String::as_str) == Some(normalized.as_str()) {
            return false;
        }
        if self.entries.len() >= MAX_ENTRIES {
            self.entries.pop_back();
        }
        self.entries.push_front(normalized);
        self.revision = self.revision.wrapping_add(1);
        true
    }

    /// Reads current plain text from the OS clipboard and stores it if changed.
    pub(super) fn capture_from_os(&mut self, hwnd: HWND) -> bool {
        let Some(text) = read_clipboard_text(hwnd) else {
            return false;
        };
        self.push(&text)
    }

    /// Writes the entry at `index` back to the OS clipboard without duplicating it
    /// when Windows echoes `WM_CLIPBOARDUPDATE`.
    pub(super) fn copy_to_os(&mut self, hwnd: HWND, index: usize) -> bool {
        let Some(text) = self.entries.get(index).cloned() else {
            return false;
        };
        if let Err(error) = write_clipboard_text(hwnd, &text) {
            muelle_shell::log::line(&format!("copiar historial al portapapeles: {error:#}"));
            return false;
        }
        self.ignore_echo = Some(text);
        true
    }

    pub(super) fn entries(&self) -> &VecDeque<String> {
        &self.entries
    }

    pub(super) fn revision(&self) -> u64 {
        self.revision
    }

    pub(super) fn max_scroll(&self) -> usize {
        self.entries.len().saturating_sub(VISIBLE_ROWS)
    }
}

impl Drop for ClipboardHistory {
    fn drop(&mut self) {
        if let Some(hwnd) = self.listener_hwnd.take() {
            // SAFETY: Unregistering the listener registered by this ClipboardHistory.
            unsafe {
                let _ = RemoveClipboardFormatListener(hwnd);
            }
        }
    }
}

struct ClipboardLock;

impl ClipboardLock {
    fn acquire(hwnd: HWND) -> Option<Self> {
        // SAFETY: Opening the OS clipboard for our live window; closed in Drop.
        unsafe { OpenClipboard(Some(hwnd)).ok().map(|()| Self) }
    }
}

impl Drop for ClipboardLock {
    fn drop(&mut self) {
        // SAFETY: Matches a successful `OpenClipboard` in `acquire`.
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

fn read_clipboard_text(hwnd: HWND) -> Option<String> {
    let format = u32::from(CF_UNICODETEXT.0);
    // Fast-path: skip opening the clipboard for images, files or custom formats.
    // SAFETY: Read-only format availability query.
    if unsafe { IsClipboardFormatAvailable(format) }.is_err() {
        return None;
    }
    let _lock = ClipboardLock::acquire(hwnd)?;
    // SAFETY: Clipboard is open and CF_UNICODETEXT is available.
    let handle = unsafe { GetClipboardData(format).ok()? };
    if handle.is_invalid() {
        return None;
    }
    let global = HGLOBAL(handle.0);
    // SAFETY: Valid global handle owned by the OS while the clipboard is open.
    let size_bytes = unsafe { GlobalSize(global) };
    let max_units = size_bytes / size_of::<u16>();
    if max_units == 0 {
        return None;
    }
    // SAFETY: Locking global handle for read-only UTF-16 slice access, unlocked below.
    let ptr = unsafe { GlobalLock(global) } as *const u16;
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `ptr` is valid for at least `max_units` `u16` elements while locked.
    let units = unsafe { std::slice::from_raw_parts(ptr, max_units) };
    let len = units.iter().position(|&c| c == 0).unwrap_or(units.len());
    let text = String::from_utf16_lossy(&units[..len]);
    // SAFETY: Balancing the successful `GlobalLock` above.
    unsafe {
        let _ = GlobalUnlock(global);
    }
    Some(text)
}

fn write_clipboard_text(hwnd: HWND, text: &str) -> Result<()> {
    let format = u32::from(CF_UNICODETEXT.0);
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    let bytes = wide.len() * size_of::<u16>();

    // SAFETY: Allocating movable global memory for SetClipboardData transfer.
    let global = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes)? };
    // SAFETY: Locking our newly allocated buffer before copying UTF-16 units.
    let ptr = unsafe { GlobalLock(global) } as *mut u16;
    if ptr.is_null() {
        // SAFETY: Allocation failed to lock; release before returning error.
        unsafe {
            let _ = GlobalFree(Some(global));
        }
        anyhow::bail!("GlobalLock devolvió nulo");
    }
    // SAFETY: Buffer size equals `wide.len() * size_of::<u16>()`.
    unsafe {
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        let _ = GlobalUnlock(global);
    }

    let Some(_lock) = ClipboardLock::acquire(hwnd) else {
        // SAFETY: Clipboard could not be opened; we still own `global`.
        unsafe {
            let _ = GlobalFree(Some(global));
        }
        anyhow::bail!("el portapapeles está ocupado por otra aplicación");
    };
    // SAFETY: Clipboard is locked by this thread.
    if let Err(error) = unsafe { EmptyClipboard() } {
        unsafe {
            let _ = GlobalFree(Some(global));
        }
        return Err(error.into());
    }
    // SAFETY: Ownership transfers to Windows only when SetClipboardData succeeds.
    if let Err(error) = unsafe { SetClipboardData(format, Some(HANDLE(global.0))) } {
        unsafe {
            let _ = GlobalFree(Some(global));
        }
        return Err(error.into());
    }
    Ok(())
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn preview_line(text: &str) -> String {
    let mut out = String::with_capacity(PREVIEW_MAX_CHARS.min(text.len()));
    let mut last_space = true;
    let mut count = 0usize;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !last_space {
                if count >= PREVIEW_MAX_CHARS {
                    out.push('…');
                    break;
                }
                out.push(' ');
                count += 1;
                last_space = true;
            }
        } else {
            if count >= PREVIEW_MAX_CHARS {
                out.push('…');
                break;
            }
            out.push(ch);
            count += 1;
            last_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

#[expect(
    clippy::too_many_arguments,
    reason = "Clipboard view needs history slice, scroll/copied state, geometry and hit collector"
)]
pub(super) fn draw_tab(
    gfx: &Gfx,
    layers: &windows::UI::Composition::VisualCollection,
    geometry: IslandGeometry,
    bounds: ViewBounds,
    history: Option<&ClipboardHistory>,
    scroll: usize,
    copied_index: Option<usize>,
    hits: &mut Vec<IslandHit>,
) -> Result<()> {
    let c = &gfx.compositor;
    let px = |v: f32| geometry.px(v);
    let pad = px(14.0);
    let entries = history.map(ClipboardHistory::entries);
    let total = entries.map_or(0, VecDeque::len);

    if total == 0 {
        let card_w = (bounds.width - pad * 2.0).max(0.0);
        let card_h = (bounds.height - px(20.0)).max(0.0);
        let card_y = bounds.top + px(8.0);
        add_rounded_box(
            c,
            layers,
            pad,
            card_y,
            card_w,
            card_h,
            px(12.0),
            bounds.control_fill,
            Some(bounds.border),
        )?;
        let title_y = card_y + card_h / 2.0 - px(17.0);
        add_panel_text(
            gfx,
            layers,
            "Clipboard is empty",
            pad + px(18.0),
            title_y,
            bounds.scale,
            13.0,
            true,
            bounds.ink,
            0.9,
        )?;
        add_panel_text(
            gfx,
            layers,
            "Copy text in any app to keep up to 20 snippets here",
            pad + px(18.0),
            title_y + px(20.0),
            bounds.scale,
            11.0,
            false,
            bounds.ink,
            0.62,
        )?;
        return Ok(());
    }

    let Some(entries) = entries else {
        return Ok(());
    };
    let max_scroll = total.saturating_sub(VISIBLE_ROWS);
    let start = scroll.min(max_scroll);
    let end = (start + VISIBLE_ROWS).min(total);
    let row_w = (bounds.width - pad * 2.0).max(0.0);
    let row_h = px(ROW_HEIGHT);
    let row_gap = px(ROW_GAP);
    let mut y = bounds.top + px(TOP_PAD);

    let copied_fill = if bounds.light {
        rgba(22, 138, 72, 28)
    } else {
        rgba(64, 212, 128, 36)
    };
    let copied_border = if bounds.light {
        rgba(22, 138, 72, 110)
    } else {
        rgba(96, 232, 152, 130)
    };

    for index in start..end {
        let Some(entry) = entries.get(index) else {
            break;
        };
        let is_copied = copied_index == Some(index);
        add_rounded_box(
            c,
            layers,
            pad,
            y,
            row_w,
            row_h,
            px(8.0),
            if is_copied {
                copied_fill
            } else {
                bounds.control_fill
            },
            Some(if is_copied {
                copied_border
            } else {
                bounds.border
            }),
        )?;

        let preview = preview_line(entry);
        let badge_reserve = if is_copied { px(68.0) } else { px(34.0) };
        let text_x = pad + px(12.0);
        let max_text_w = (row_w - px(24.0) - badge_reserve).max(px(40.0));
        let line = gfx.text_brush_fitted(&preview, bounds.scale, 11.5, false, bounds.ink, max_text_w)?;
        add_visual(
            c,
            layers,
            &line.brush.cast()?,
            text_x,
            y + (row_h - line.height) / 2.0,
            line.width,
            line.height,
        )?
        .SetOpacity(0.92)?;

        let right_text = if is_copied {
            "Copied".to_owned()
        } else {
            format!("{}", index + 1)
        };
        let badge = gfx.text_brush_sized(
            &right_text,
            bounds.scale,
            10.0,
            is_copied,
            bounds.ink,
        )?;
        add_visual(
            c,
            layers,
            &badge.brush.cast()?,
            pad + row_w - px(10.0) - badge.width,
            y + (row_h - badge.height) / 2.0,
            badge.width,
            badge.height,
        )?
        .SetOpacity(if is_copied { 0.95 } else { 0.45 })?;

        hits.push(geometry.hit(pad, y, row_w, row_h, IslandAction::CopyClipboard(index)));
        y += row_h + row_gap;
    }

    if total > VISIBLE_ROWS {
        let footer = format!("{}-{} of {total} · scroll", start + 1, end);
        add_panel_text_right(
            gfx,
            layers,
            &footer,
            pad + row_w - px(4.0),
            bounds.top + bounds.height - px(BOTTOM_PAD + 14.0),
            bounds.scale,
            9.5,
            false,
            bounds.ink,
            0.52,
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_caps_at_twenty_and_skips_consecutive_duplicates() {
        let mut history = ClipboardHistory::default();
        assert!(!history.push("   \r\n\t "));
        assert!(history.push("first"));
        assert!(!history.push("first"));
        assert!(history.push("second"));
        assert!(history.push("first")); // Non-consecutive duplicate is kept.
        assert_eq!(history.entries().len(), 3);
        assert_eq!(history.entries().front().map(String::as_str), Some("first"));

        for i in 0..25 {
            assert!(history.push(&format!("item-{i}")));
        }
        assert_eq!(history.entries().len(), MAX_ENTRIES);
        assert_eq!(
            history.entries().front().map(String::as_str),
            Some("item-24")
        );
        assert_eq!(history.entries().back().map(String::as_str), Some("item-5"));
    }

    #[test]
    fn long_text_is_truncated_safely_on_char_boundary() {
        let mut history = ClipboardHistory::default();
        let long = "á".repeat(MAX_ENTRY_CHARS + 50);
        assert!(history.push(&long));
        let Some(stored) = history.entries().front() else {
            panic!("entry should be stored");
        };
        assert_eq!(stored.chars().count(), MAX_ENTRY_CHARS + 1);
        assert!(stored.ends_with('…'));
    }

    #[test]
    fn self_copy_echo_is_ignored_once() {
        let mut history = ClipboardHistory::default();
        assert!(history.push("alpha"));
        assert!(history.push("beta"));
        history.ignore_echo = Some("alpha".to_owned());
        assert!(!history.push("alpha"));
        // Subsequent real copy of "alpha" is recorded normally.
        assert!(history.push("alpha"));
        assert_eq!(history.entries().front().map(String::as_str), Some("alpha"));
    }

    #[test]
    fn preview_line_collapses_whitespace_and_truncates() {
        assert_eq!(preview_line("  hello\r\n\tworld  "), "hello world");
        let long = "x".repeat(PREVIEW_MAX_CHARS + 20);
        let preview = preview_line(&long);
        assert_eq!(preview.chars().count(), PREVIEW_MAX_CHARS + 1);
        assert!(preview.ends_with('…'));
    }
}
