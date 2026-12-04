//! Native OLE File Shelf (drag-in via `IDropTarget` + drag-out via `DoDragDrop`).
//! Stores only lightweight `PathBuf` + display name entries (max 15, zero file
//! bytes copied in RAM or on disk) and does zero background polling.

use std::{
    cell::RefCell,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::Result;
use windows::{
    Win32::{
        Foundation::{
            DATA_S_SAMEFORMATETC, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS,
            DV_E_FORMATETC, E_NOTIMPL, GlobalFree, HGLOBAL, HWND, OLE_E_ADVISENOTSUPPORTED, POINT,
            POINTL, S_FALSE, S_OK,
        },
        System::{
            Com::{
                DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IDataObject,
                IDataObject_Impl, IEnumFORMATETC, IEnumFORMATETC_Impl, IEnumSTATDATA, STGMEDIUM,
                STGMEDIUM_0, TYMED_HGLOBAL,
            },
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
            Ole::{
                CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_NONE,
                DoDragDrop, IDropSource, IDropSource_Impl, IDropTarget, IDropTarget_Impl,
                RegisterDragDrop, RevokeDragDrop,
            },
            SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS},
        },
        UI::Shell::DROPFILES,
    },
    core::{BOOL, HRESULT, Interface, Ref, implement},
};

use super::{
    Gfx, IslandAction, IslandGeometry, IslandHit, add_panel_text, add_panel_text_right,
    add_rounded_box, add_visual, notch::ViewBounds, rgba,
};
use crate::app;

pub(super) const MAX_ITEMS: usize = 15;
pub(super) const VISIBLE_ROWS: usize = 5;
const HEADER_TOP: f32 = 8.0;
const CLEAR_HEIGHT: f32 = 22.0;
const HEADER_GAP: f32 = 8.0;
const ROW_HEIGHT: f32 = 32.0;
const ROW_GAP: f32 = 6.0;
const FOOTER_HEIGHT: f32 = 18.0;
const BOTTOM_PAD: f32 = 14.0;
/// Exact sum of header, 5 rows + gaps, footer and bottom radius clearance.
pub(super) const CONTENT_HEIGHT: f32 = HEADER_TOP
    + CLEAR_HEIGHT
    + HEADER_GAP
    + VISIBLE_ROWS as f32 * ROW_HEIGHT
    + (VISIBLE_ROWS - 1) as f32 * ROW_GAP
    + FOOTER_HEIGHT
    + BOTTOM_PAD;
pub(super) const DRAG_THRESHOLD_PX: f32 = 4.0;

/// Prevents the notch from accepting its own drag-out operation as a drop-in.
static DRAG_OUT_ACTIVE: AtomicBool = AtomicBool::new(false);

struct DragOutGuard;

impl DragOutGuard {
    fn enter() -> Option<Self> {
        (!DRAG_OUT_ACTIVE.swap(true, Ordering::AcqRel)).then_some(Self)
    }
}

impl Drop for DragOutGuard {
    fn drop(&mut self) {
        DRAG_OUT_ACTIVE.store(false, Ordering::Release);
    }
}

/// Lightweight metadata entry stored in the File Shelf (path only, zero file copies).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ShelfItem {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
}

impl ShelfItem {
    fn from_path(path: PathBuf) -> Self {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .map_or_else(|| path.to_string_lossy().into_owned(), str::to_owned);
        let is_dir = path.is_dir();
        Self { path, name, is_dir }
    }
}

/// Bounded in-memory file shelf holding up to `MAX_ITEMS` deduplicated paths.
#[derive(Default)]
pub(super) struct FileShelf {
    items: Vec<ShelfItem>,
    revision: u64,
}

impl FileShelf {
    /// Adds paths to the shelf, skipping empties, case-insensitive duplicates and
    /// anything past `MAX_ITEMS`. Returns how many items were added.
    pub(super) fn add_paths<I, P>(&mut self, paths: I) -> usize
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        let mut added = 0usize;
        for path in paths {
            if self.items.len() >= MAX_ITEMS {
                break;
            }
            let path: PathBuf = path.into();
            let raw = path.to_string_lossy();
            if raw.trim().is_empty() {
                continue;
            }
            if self
                .items
                .iter()
                .any(|existing| existing.path.to_string_lossy().eq_ignore_ascii_case(&raw))
            {
                continue;
            }
            self.items.push(ShelfItem::from_path(path));
            added += 1;
        }
        if added > 0 {
            self.revision = self.revision.wrapping_add(1);
        }
        added
    }

    pub(super) fn remove(&mut self, index: usize) -> bool {
        if index >= self.items.len() {
            return false;
        }
        self.items.remove(index);
        self.revision = self.revision.wrapping_add(1);
        true
    }

    pub(super) fn clear(&mut self) -> bool {
        if self.items.is_empty() {
            return false;
        }
        self.items.clear();
        self.revision = self.revision.wrapping_add(1);
        true
    }

    pub(super) fn get(&self, index: usize) -> Option<&ShelfItem> {
        self.items.get(index)
    }

    pub(super) fn items(&self) -> &[ShelfItem] {
        &self.items
    }

    pub(super) fn revision(&self) -> u64 {
        self.revision
    }

    pub(super) fn max_scroll(&self) -> usize {
        self.items.len().saturating_sub(VISIBLE_ROWS)
    }
}

/// Registers an OLE `IDropTarget` on a `MenuBar` window (primary or mirror).
pub(super) fn register_drop_target(hwnd: HWND) -> bool {
    let target: IDropTarget = NotchDropTarget {
        hwnd: hwnd.0 as isize,
        files: RefCell::new(Vec::new()),
    }
    .into();
    // SAFETY: `hwnd` is a live top-level window on the STA UI thread; revoked in Drop.
    unsafe { RegisterDragDrop(hwnd, &target).is_ok() }
}

pub(super) fn revoke_drop_target(hwnd: HWND, registered: &mut bool) {
    if *registered {
        // SAFETY: Balances a successful `RegisterDragDrop` on this live window.
        unsafe {
            let _ = RevokeDragDrop(hwnd);
        }
        *registered = false;
    }
}

#[implement(IDropTarget)]
struct NotchDropTarget {
    hwnd: isize,
    files: RefCell<Vec<String>>,
}

fn write_effect(effect: *mut DROPEFFECT, chosen: DROPEFFECT) {
    if effect.is_null() {
        return;
    }
    // SAFETY: OLE passes a valid in/out pointer of allowed effects.
    unsafe {
        *effect = DROPEFFECT((*effect).0 & chosen.0);
    }
}

impl IDropTarget_Impl for NotchDropTarget_Impl {
    fn DragEnter(
        &self,
        data: Ref<IDataObject>,
        _keys: MODIFIERKEYS_FLAGS,
        point: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        if DRAG_OUT_ACTIVE.load(Ordering::Acquire) {
            write_effect(effect, DROPEFFECT_NONE);
            return Ok(());
        }
        let files = data.ok().map(crate::drop::dropped_files).unwrap_or_default();
        let has_files = !files.is_empty();
        // Avoid panicking under `panic = "abort"` if OLE ever re-enters a callback.
        if let Ok(mut slot) = self.files.try_borrow_mut() {
            *slot = files;
        }
        let chosen = if has_files {
            app::menu_bar_shelf_drag_enter(self.hwnd, point.x, point.y)
        } else {
            DROPEFFECT_NONE
        };
        write_effect(effect, chosen);
        Ok(())
    }

    fn DragOver(
        &self,
        _keys: MODIFIERKEYS_FLAGS,
        point: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        let empty = self
            .files
            .try_borrow()
            .map_or(true, |files| files.is_empty());
        if DRAG_OUT_ACTIVE.load(Ordering::Acquire) || empty {
            write_effect(effect, DROPEFFECT_NONE);
            return Ok(());
        }
        write_effect(
            effect,
            app::menu_bar_shelf_drag_over(self.hwnd, point.x, point.y),
        );
        Ok(())
    }

    fn DragLeave(&self) -> windows::core::Result<()> {
        if let Ok(mut files) = self.files.try_borrow_mut() {
            files.clear();
        }
        app::menu_bar_shelf_drag_leave(self.hwnd);
        Ok(())
    }

    fn Drop(
        &self,
        data: Ref<IDataObject>,
        _keys: MODIFIERKEYS_FLAGS,
        point: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        if DRAG_OUT_ACTIVE.load(Ordering::Acquire) {
            if let Ok(mut files) = self.files.try_borrow_mut() {
                files.clear();
            }
            write_effect(effect, DROPEFFECT_NONE);
            return Ok(());
        }
        let mut files = self
            .files
            .try_borrow_mut()
            .map(|mut slot| std::mem::take(&mut *slot))
            .unwrap_or_default();
        if files.is_empty() {
            files = data.ok().map(crate::drop::dropped_files).unwrap_or_default();
        }
        let chosen = if files.is_empty() {
            DROPEFFECT_NONE
        } else {
            app::menu_bar_shelf_drop(self.hwnd, files, point.x, point.y)
        };
        write_effect(effect, chosen);
        Ok(())
    }
}

/// Builds a fresh `CF_HDROP` `HGLOBAL` (`DROPFILES` + double-NUL UTF-16 path)
/// ready to transfer to an OLE drag-and-drop consumer.
fn build_hdrop_hglobal(path: &Path) -> windows::core::Result<HGLOBAL> {
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    wide.push(0);
    let header_size = size_of::<DROPFILES>();
    let total_bytes = header_size + wide.len() * size_of::<u16>();

    // SAFETY: Allocating movable global memory for `STGMEDIUM` transfer.
    let global = unsafe { GlobalAlloc(GMEM_MOVEABLE, total_bytes)? };
    // SAFETY: Locking our newly allocated buffer before writing header + UTF-16 path.
    let ptr = unsafe { GlobalLock(global) } as *mut u8;
    if ptr.is_null() {
        // SAFETY: Failed to lock our own allocation; release immediately.
        unsafe {
            let _ = GlobalFree(Some(global));
        }
        return Err(windows::core::Error::from_thread());
    }
    let header = DROPFILES {
        pFiles: header_size as u32,
        pt: POINT::default(),
        fNC: BOOL(0),
        fWide: BOOL(1),
    };
    // SAFETY: Buffer was sized for `header_size + wide.len() * 2` bytes.
    unsafe {
        std::ptr::write_unaligned(ptr.cast::<DROPFILES>(), header);
        std::ptr::copy_nonoverlapping(
            wide.as_ptr().cast::<u8>(),
            ptr.add(header_size),
            wide.len() * size_of::<u16>(),
        );
        let _ = GlobalUnlock(global);
    }
    Ok(global)
}

fn hdrop_format_etc() -> FORMATETC {
    FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    }
}

fn matches_hdrop(format: *const FORMATETC) -> bool {
    if format.is_null() {
        return false;
    }
    // SAFETY: OLE passes a valid `FORMATETC` pointer when non-null.
    let fmt = unsafe { &*format };
    fmt.cfFormat == CF_HDROP.0
        && fmt.dwAspect == DVASPECT_CONTENT.0
        && (fmt.tymed & TYMED_HGLOBAL.0 as u32) != 0
}

#[implement(IEnumFORMATETC)]
struct SingleFormatEnum {
    done: AtomicBool,
}

impl IEnumFORMATETC_Impl for SingleFormatEnum_Impl {
    fn Next(
        &self,
        celt: u32,
        rgelt: *mut FORMATETC,
        pceltfetched: *mut u32,
    ) -> HRESULT {
        if celt == 0 || rgelt.is_null() {
            if !pceltfetched.is_null() {
                // SAFETY: Caller requested count out-parameter.
                unsafe { *pceltfetched = 0 };
            }
            return S_FALSE;
        }
        if self.done.swap(true, Ordering::Relaxed) {
            if !pceltfetched.is_null() {
                unsafe { *pceltfetched = 0 };
            }
            return S_FALSE;
        }
        // SAFETY: `celt >= 1` and `rgelt` is non-null.
        unsafe {
            *rgelt = hdrop_format_etc();
            if !pceltfetched.is_null() {
                *pceltfetched = 1;
            }
        }
        if celt == 1 { S_OK } else { S_FALSE }
    }

    fn Skip(&self, celt: u32) -> windows::core::Result<()> {
        if celt == 0 {
            return Ok(());
        }
        if !self.done.swap(true, Ordering::Relaxed) && celt == 1 {
            Ok(())
        } else {
            Err(S_FALSE.into())
        }
    }

    fn Reset(&self) -> windows::core::Result<()> {
        self.done.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn Clone(&self) -> windows::core::Result<IEnumFORMATETC> {
        Ok(SingleFormatEnum {
            done: AtomicBool::new(self.done.load(Ordering::Relaxed)),
        }
        .into())
    }
}

#[implement(IDataObject)]
struct HdropDataObject {
    path: PathBuf,
}

impl IDataObject_Impl for HdropDataObject_Impl {
    fn GetData(&self, pformatetcin: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
        if !matches_hdrop(pformatetcin) {
            return Err(DV_E_FORMATETC.into());
        }
        let global = build_hdrop_hglobal(&self.path)?;
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: global },
            pUnkForRelease: std::mem::ManuallyDrop::new(None),
        })
    }

    fn GetDataHere(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *mut STGMEDIUM,
    ) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        if matches_hdrop(pformatetc) {
            S_OK
        } else {
            DV_E_FORMATETC
        }
    }

    fn GetCanonicalFormatEtc(
        &self,
        _pformatectin: *const FORMATETC,
        pformatetcout: *mut FORMATETC,
    ) -> HRESULT {
        if !pformatetcout.is_null() {
            // SAFETY: Caller owns `pformatetcout`.
            unsafe {
                (*pformatetcout).ptd = std::ptr::null_mut();
            }
        }
        DATA_S_SAMEFORMATETC
    }

    fn SetData(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *const STGMEDIUM,
        _frelease: BOOL,
    ) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EnumFormatEtc(&self, dwdirection: u32) -> windows::core::Result<IEnumFORMATETC> {
        if dwdirection == DATADIR_GET.0 as u32 {
            Ok(SingleFormatEnum {
                done: AtomicBool::new(false),
            }
            .into())
        } else {
            Err(E_NOTIMPL.into())
        }
    }

    fn DAdvise(
        &self,
        _pformatetc: *const FORMATETC,
        _advf: u32,
        _padvsink: Ref<IAdviseSink>,
    ) -> windows::core::Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _dwconnection: u32) -> windows::core::Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

#[implement(IDropSource)]
struct ShelfDropSource;

impl IDropSource_Impl for ShelfDropSource_Impl {
    fn QueryContinueDrag(&self, fescapepressed: BOOL, grfkeystate: MODIFIERKEYS_FLAGS) -> HRESULT {
        if fescapepressed.as_bool() {
            DRAGDROP_S_CANCEL
        } else if (grfkeystate.0 & MK_LBUTTON.0) == 0 {
            DRAGDROP_S_DROP
        } else {
            S_OK
        }
    }

    fn GiveFeedback(&self, _dweffect: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// Starts a native OLE drag-out operation providing `path` as `CF_HDROP`.
/// Must be called OUTSIDE the `App` borrow (via `Outside::ShelfDragOut`) because
/// `DoDragDrop` runs a nested Win32 modal message loop.
pub fn start_drag_out(path: &Path) {
    let Some(_guard) = DragOutGuard::enter() else {
        return;
    };
    let data: IDataObject = HdropDataObject {
        path: path.to_path_buf(),
    }
    .into();
    let source: IDropSource = ShelfDropSource.into();
    let mut effect = DROPEFFECT_NONE;
    // SAFETY: UI thread initialized OLE at startup; COM objects stay alive for the call.
    let _ = unsafe { DoDragDrop(&data, &source, DROPEFFECT_COPY | DROPEFFECT_LINK, &mut effect) };
}

#[expect(
    clippy::too_many_arguments,
    reason = "File Shelf renderer needs shelf items, scroll, drag-hover highlight, geometry and hits"
)]
pub(super) fn draw_tab(
    gfx: &Gfx,
    layers: &windows::UI::Composition::VisualCollection,
    geometry: IslandGeometry,
    bounds: ViewBounds,
    shelf: Option<&FileShelf>,
    scroll: usize,
    drag_hovering: bool,
    hits: &mut Vec<IslandHit>,
) -> Result<()> {
    let c = &gfx.compositor;
    let px = |v: f32| geometry.px(v);
    let pad = px(14.0);
    let items = shelf.map_or(&[][..], FileShelf::items);
    let total = items.len();

    let drop_border = if bounds.light {
        rgba(38, 120, 232, 165)
    } else {
        rgba(110, 178, 255, 180)
    };
    let drop_fill = if bounds.light {
        rgba(38, 120, 232, 22)
    } else {
        rgba(110, 178, 255, 28)
    };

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
            if drag_hovering {
                drop_fill
            } else {
                bounds.control_fill
            },
            Some(if drag_hovering {
                drop_border
            } else {
                bounds.border
            }),
        )?;
        let title_y = card_y + card_h / 2.0 - px(17.0);
        add_panel_text(
            gfx,
            layers,
            if drag_hovering {
                "Release to add to File Shelf"
            } else {
                "Drop files onto the notch"
            },
            pad + px(18.0),
            title_y,
            bounds.scale,
            13.0,
            true,
            bounds.ink,
            0.92,
        )?;
        add_panel_text(
            gfx,
            layers,
            "Stage up to 15 paths (zero copies) and drag them anywhere",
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

    let row_w = (bounds.width - pad * 2.0).max(0.0);
    let header_y = bounds.top + px(HEADER_TOP);
    let status = if drag_hovering {
        format!("{total}/{MAX_ITEMS} · drop to add")
    } else {
        format!("{total}/{MAX_ITEMS} staged · drag out to use")
    };
    add_panel_text(
        gfx,
        layers,
        &status,
        pad + px(4.0),
        header_y + px(4.0),
        bounds.scale,
        10.0,
        false,
        bounds.ink,
        0.62,
    )?;

    let clear_w = px(48.0);
    let clear_h = px(CLEAR_HEIGHT);
    let clear_x = pad + row_w - clear_w;
    add_rounded_box(
        c,
        layers,
        clear_x,
        header_y,
        clear_w,
        clear_h,
        px(6.0),
        bounds.control_fill,
        Some(bounds.border),
    )?;
    let clear_lbl = gfx.text_brush_sized("Clear", bounds.scale, 10.0, true, bounds.ink)?;
    add_visual(
        c,
        layers,
        &clear_lbl.brush.cast()?,
        clear_x + (clear_w - clear_lbl.width) / 2.0,
        header_y + (clear_h - clear_lbl.height) / 2.0,
        clear_lbl.width,
        clear_lbl.height,
    )?
    .SetOpacity(0.85)?;
    hits.push(geometry.hit(
        clear_x,
        header_y,
        clear_w,
        clear_h,
        IslandAction::ClearShelf,
    ));

    let max_scroll = total.saturating_sub(VISIBLE_ROWS);
    let start = scroll.min(max_scroll);
    let end = (start + VISIBLE_ROWS).min(total);
    let row_h = px(ROW_HEIGHT);
    let row_gap = px(ROW_GAP);
    let remove_size = px(22.0);
    let mut y = header_y + clear_h + px(HEADER_GAP);

    for index in start..end {
        let Some(item) = items.get(index) else {
            break;
        };
        add_rounded_box(
            c,
            layers,
            pad,
            y,
            row_w,
            row_h,
            px(8.0),
            bounds.control_fill,
            Some(if drag_hovering {
                drop_border
            } else {
                bounds.border
            }),
        )?;

        let glyph = if item.is_dir { '\u{E8B7}' } else { '\u{E8A5}' };
        let icon = gfx.glyph_brush(&[(glyph, 0.82)], bounds.scale, bounds.ink)?;
        add_visual(
            c,
            layers,
            &icon.brush.cast()?,
            pad + px(10.0),
            y + (row_h - icon.height) / 2.0,
            icon.width,
            icon.height,
        )?;

        let remove_x = pad + row_w - remove_size - px(6.0);
        let remove_y = y + (row_h - remove_size) / 2.0;
        let text_x = pad + px(10.0) + icon.width + px(8.0);
        let max_text_w = (remove_x - text_x - px(8.0)).max(px(40.0));
        let label = gfx.text_brush_fitted(
            &item.name,
            bounds.scale,
            11.5,
            false,
            bounds.ink,
            max_text_w,
        )?;
        add_visual(
            c,
            layers,
            &label.brush.cast()?,
            text_x,
            y + (row_h - label.height) / 2.0,
            label.width,
            label.height,
        )?
        .SetOpacity(0.92)?;

        let cross = gfx.glyph_brush(&[('\u{E711}', 0.65)], bounds.scale, bounds.ink)?;
        add_visual(
            c,
            layers,
            &cross.brush.cast()?,
            remove_x + (remove_size - cross.width) / 2.0,
            remove_y + (remove_size - cross.height) / 2.0,
            cross.width,
            cross.height,
        )?;

        hits.push(geometry.hit(
            remove_x,
            remove_y,
            remove_size,
            remove_size,
            IslandAction::RemoveShelf(index),
        ));
        hits.push(geometry.hit(
            pad,
            y,
            (remove_x - pad).max(0.0),
            row_h,
            IslandAction::ShelfDrag(index),
        ));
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
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

    #[test]
    fn shelf_deduplicates_case_insensitively_and_caps_at_fifteen() {
        let mut shelf = FileShelf::default();
        assert_eq!(shelf.add_paths(["   ", "C:\\Temp\\Notes.txt"]), 1);
        assert_eq!(shelf.add_paths(["c:\\temp\\notes.txt"]), 0);
        assert_eq!(shelf.items().len(), 1);
        assert_eq!(shelf.items()[0].name, "Notes.txt");

        let many: Vec<String> = (0..25).map(|i| format!("C:\\Temp\\file_{i}.bin")).collect();
        let added = shelf.add_paths(many);
        assert_eq!(added, MAX_ITEMS - 1);
        assert_eq!(shelf.items().len(), MAX_ITEMS);

        assert!(shelf.remove(0));
        assert_eq!(shelf.items().len(), MAX_ITEMS - 1);
        assert!(shelf.clear());
        assert!(shelf.items().is_empty());
        assert!(!shelf.clear());
    }

    #[test]
    fn hdrop_data_object_roundtrips_path_without_copying_file_bytes() -> windows::core::Result<()> {
        let sample = PathBuf::from(r"C:\Users\demo\Documents\report final.pdf");
        let data: IDataObject = HdropDataObject {
            path: sample.clone(),
        }
        .into();
        let fmt = hdrop_format_etc();
        // SAFETY: Valid COM interface calls on our own `IDataObject`.
        unsafe {
            assert_eq!(data.QueryGetData(&fmt), S_OK);
            let mut medium = data.GetData(&fmt)?;
            assert_eq!(medium.tymed, TYMED_HGLOBAL.0 as u32);
            let drop = HDROP(medium.u.hGlobal.0);
            assert_eq!(DragQueryFileW(drop, u32::MAX, None), 1);
            let len = DragQueryFileW(drop, 0, None) as usize;
            let mut buf = vec![0u16; len + 1];
            DragQueryFileW(drop, 0, Some(&mut buf));
            let decoded = String::from_utf16_lossy(&buf[..len]);
            assert_eq!(decoded, sample.to_string_lossy());
            windows::Win32::System::Ole::ReleaseStgMedium(&mut medium);
        }
        Ok(())
    }
}
