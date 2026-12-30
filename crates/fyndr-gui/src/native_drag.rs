use crate::file_drop::Files;
use eframe::egui::{Context, DragAndDrop};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::System::Com::IDataObject;
use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_MOVE, OleInitialize, OleUninitialize};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetActiveWindow, GetAsyncKeyState, ReleaseCapture, VK_LBUTTON};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{BHID_DataObject, ILCreateFromPathW, ILFree, SHCreateShellItemArrayFromIDLists, SHDoDragDrop};
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetWindowRect};
use windows::core::PCWSTR;

struct Pidl(*mut ITEMIDLIST);

impl Drop for Pidl {
    fn drop(&mut self) {
        // SAFETY: pointer returned by ILCreateFromPathW and owned by this guard.
        unsafe { ILFree(Some(self.0)) }
    }
}

struct Ole;

impl Drop for Ole {
    fn drop(&mut self) {
        // SAFETY: balanced with successful OleInitialize on this thread.
        unsafe { OleUninitialize() }
    }
}

/// Runs the modal shell drag loop. The returned effect is not trusted: an optimized shell move
/// reports `DROPEFFECT_NONE` although the files moved, so callers refresh after every drag.
fn start(hwnd: HWND, paths: &[PathBuf]) -> Result<(), String> {
    // SAFETY: all calls run on the GUI thread, with owned PIDLs and COM handles
    // kept alive through the native drag loop.
    unsafe {
        OleInitialize(None).map_err(|e| e.to_string())?;
        let _ole = Ole;
        let mut items = Vec::with_capacity(paths.len());
        for path in paths {
            let wide = path.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();
            let ptr = ILCreateFromPathW(PCWSTR(wide.as_ptr()));
            if ptr.is_null() {
                return Err(format!("Dosya sürüklenemedi: {}", path.display()));
            }
            items.push(Pidl(ptr));
        }
        let raw = items.iter().map(|p| p.0.cast_const()).collect::<Vec<_>>();
        let array = SHCreateShellItemArrayFromIDLists(&raw).map_err(|e| e.to_string())?;
        let data: IDataObject = array.BindToHandler(None, &BHID_DataObject).map_err(|e| e.to_string())?;
        let _ = ReleaseCapture();
        SHDoDragDrop(Some(hwnd), &data, None, DROPEFFECT_COPY | DROPEFFECT_MOVE)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

/// Hands an in-app drag that left the window over to Windows. `Ok(true)`: a native drag ran.
pub fn handoff(ctx: &Context) -> Result<bool, String> {
    if !DragAndDrop::has_payload_of_type::<Files>(ctx) {
        return Ok(false);
    }
    let mut pos = POINT::default();
    let mut rect = RECT::default();
    // SAFETY: Win32 fills the two writable structs; the active HWND belongs to this thread.
    let hwnd = unsafe {
        let hwnd = GetActiveWindow();
        if hwnd.0.is_null() || GetAsyncKeyState(VK_LBUTTON.0 as i32) >= 0
            || GetCursorPos(&mut pos).is_err() || GetWindowRect(hwnd, &mut rect).is_err()
        {
            return Ok(false);
        }
        hwnd
    };
    if pos.x >= rect.left && pos.x < rect.right && pos.y >= rect.top && pos.y < rect.bottom {
        return Ok(false);
    }
    let Some(files) = DragAndDrop::take_payload::<Files>(ctx) else { return Ok(false) };
    ctx.stop_dragging();
    if files.paths.is_empty() { return Ok(false); }
    start(hwnd, &files.paths).map(|()| true)
}
