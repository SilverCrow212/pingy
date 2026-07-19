//! Hand-rolled Win32/GDI FFI — only what the widget shell uses.
//!
//! Same discipline as `pingy-core`'s icmp/tls/local_host modules: declare the
//! few functions we call against import libs that ship with the GNU toolchain
//! (`libuser32.a`, `libgdi32.a`, `libkernel32.a`), so no `windows-sys` /
//! raw-dylib (the windows-gnu dlltool gap) and no new vendored crates.

#![allow(non_snake_case, clippy::too_many_arguments, dead_code)]

use std::ffi::c_void;

pub type Hwnd = isize;
pub type Hdc = isize;
pub type Handle = isize;
pub type WndProc = unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }
    pub fn width(&self) -> i32 {
        self.right - self.left
    }
    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

#[repr(C)]
pub struct Msg {
    pub hwnd: Hwnd,
    pub message: u32,
    pub w_param: usize,
    pub l_param: isize,
    pub time: u32,
    pub pt: Point,
    /// Present in current SDK headers; kept so our struct is never smaller
    /// than what `GetMessageW` writes.
    pub l_private: u32,
}

#[repr(C)]
pub struct WndClassExW {
    pub cb_size: u32,
    pub style: u32,
    pub lpfn_wnd_proc: WndProc,
    pub cb_cls_extra: i32,
    pub cb_wnd_extra: i32,
    pub h_instance: Handle,
    pub h_icon: Handle,
    pub h_cursor: Handle,
    pub hbr_background: Handle,
    pub lpsz_menu_name: *const u16,
    pub lpsz_class_name: *const u16,
    pub h_icon_sm: Handle,
}

#[repr(C)]
pub struct PaintStruct {
    pub hdc: Hdc,
    pub f_erase: i32,
    pub rc_paint: Rect,
    pub f_restore: i32,
    pub f_inc_update: i32,
    pub rgb_reserved: [u8; 32],
}

/// `DRAWITEMSTRUCT` — the owner-draw callback payload (`WM_DRAWITEM`). The
/// dialog's buttons are `BS_OWNERDRAW` so they paint in the widget's dark
/// palette instead of the system's light button chrome.
#[repr(C)]
pub struct DrawItemStruct {
    pub ctl_type: u32,
    pub ctl_id: u32,
    pub item_id: u32,
    pub item_action: u32,
    pub item_state: u32,
    pub hwnd_item: Hwnd,
    pub hdc: Hdc,
    pub rc_item: Rect,
    pub item_data: usize,
}

// ---- window/class styles --------------------------------------------------
pub const WS_OVERLAPPEDWINDOW: u32 = 0x00CF_0000;
pub const WS_POPUP: u32 = 0x8000_0000;
pub const WS_THICKFRAME: u32 = 0x0004_0000;
pub const WS_VISIBLE: u32 = 0x1000_0000;
pub const WS_CHILD: u32 = 0x4000_0000;
/// Keeps the parent's `WM_PAINT` from painting over its child controls.
pub const WS_CLIPCHILDREN: u32 = 0x0200_0000;
pub const WS_TABSTOP: u32 = 0x0001_0000;
pub const WS_VSCROLL: u32 = 0x0020_0000;
pub const WS_CAPTION: u32 = 0x00C0_0000;
pub const WS_SYSMENU: u32 = 0x0008_0000;
pub const WS_EX_DLGMODALFRAME: u32 = 0x0000_0001;
pub const WS_EX_CONTROLPARENT: u32 = 0x0001_0000;
/// Class style — without it a window never receives `WM_LBUTTONDBLCLK`.
pub const CS_DBLCLKS: u32 = 0x0008;

// ---- control styles -------------------------------------------------------
pub const ES_AUTOHSCROLL: u32 = 0x0080;
pub const ES_MULTILINE: u32 = 0x0004;
pub const ES_WANTRETURN: u32 = 0x1000;
pub const BS_OWNERDRAW: u32 = 0x000B;
/// `WM_DRAWITEM`'s `item_state` bits the button painter cares about.
pub const ODS_SELECTED: u32 = 0x0001;
pub const ODS_FOCUS: u32 = 0x0010;
pub const WS_EX_TOPMOST: u32 = 0x0000_0008;
pub const WS_EX_APPWINDOW: u32 = 0x0004_0000;
pub const WS_EX_LAYERED: u32 = 0x0008_0000;
pub const CS_HREDRAW: u32 = 0x0002;
pub const CS_VREDRAW: u32 = 0x0001;
pub const CW_USEDEFAULT: i32 = 0x8000_0000u32 as i32;
pub const SW_SHOW: i32 = 5;
pub const SW_HIDE: i32 = 0;
pub const LWA_ALPHA: u32 = 0x0002;

// ---- messages -------------------------------------------------------------
pub const WM_CREATE: u32 = 0x0001;
pub const WM_DESTROY: u32 = 0x0002;
pub const WM_SIZE: u32 = 0x0005;
pub const WM_CLOSE: u32 = 0x0010;
pub const WM_PAINT: u32 = 0x000F;
pub const WM_ERASEBKGND: u32 = 0x0014;
pub const WM_GETMINMAXINFO: u32 = 0x0024;
pub const WM_NCCALCSIZE: u32 = 0x0083;
pub const WM_NCHITTEST: u32 = 0x0084;
pub const WM_SETFONT: u32 = 0x0030;
pub const WM_KEYDOWN: u32 = 0x0100;
pub const WM_COMMAND: u32 = 0x0111;
pub const WM_CTLCOLOREDIT: u32 = 0x0133;
pub const WM_CTLCOLORSTATIC: u32 = 0x0138;
pub const WM_DRAWITEM: u32 = 0x002B;
pub const WM_MOUSEMOVE: u32 = 0x0200;
pub const WM_LBUTTONDOWN: u32 = 0x0201;
pub const WM_LBUTTONUP: u32 = 0x0202;
pub const WM_LBUTTONDBLCLK: u32 = 0x0203;
pub const WM_CAPTURECHANGED: u32 = 0x0215;
pub const MK_LBUTTON: usize = 0x0001;
pub const WM_RBUTTONDOWN: u32 = 0x0204;
pub const WM_RBUTTONUP: u32 = 0x0205;
/// Select-all range for `EM_SETSEL` (`wparam` 0, `lparam` -1).
pub const EM_SETSEL: u32 = 0x00B1;
pub const VK_ESCAPE: usize = 0x1B;
pub const VK_RETURN: usize = 0x0D;
/// `WM_COMMAND` high word for an edit control whose text changed.
pub const EN_CHANGE: u16 = 0x0300;
pub const WM_MOUSEWHEEL: u32 = 0x020A;
pub const WM_DPICHANGED: u32 = 0x02E0;
pub const WM_APP: u32 = 0x8000;
/// Posted by the probe worker after it publishes a fresh view.
pub const WM_APP_REFRESH: u32 = WM_APP + 1;
/// Tray icon callback (`NOTIFYICONDATAW.uCallbackMessage`).
pub const WM_APP_TRAY: u32 = WM_APP + 2;

// ---- hit-test results -----------------------------------------------------
pub const HTCLIENT: isize = 1;
pub const HTCAPTION: isize = 2;
pub const HTLEFT: isize = 10;
pub const HTRIGHT: isize = 11;
pub const HTTOP: isize = 12;
pub const HTTOPLEFT: isize = 13;
pub const HTTOPRIGHT: isize = 14;
pub const HTBOTTOM: isize = 15;
pub const HTBOTTOMLEFT: isize = 16;
pub const HTBOTTOMRIGHT: isize = 17;

// ---- mouse-wheel modifiers ------------------------------------------------
pub const MK_SHIFT: usize = 0x0004;
pub const MK_CONTROL: usize = 0x0008;

// ---- SetWindowPos z-order handles ----------------------------------------
pub const HWND_TOPMOST: Hwnd = -1;
pub const HWND_NOTOPMOST: Hwnd = -2;
pub const SWP_NOSIZE: u32 = 0x0001;
pub const SWP_NOMOVE: u32 = 0x0002;

// ---- message box ----------------------------------------------------------
pub const MB_YESNO: u32 = 0x0004;
pub const MB_YESNOCANCEL: u32 = 0x0003;
pub const MB_ICONQUESTION: u32 = 0x0020;
pub const MB_ICONWARNING: u32 = 0x0030;
pub const IDCANCEL: i32 = 2;
pub const IDYES: i32 = 6;
pub const IDNO: i32 = 7;

// ---- menus ----------------------------------------------------------------
pub const MF_STRING: u32 = 0x0000;
pub const MF_CHECKED: u32 = 0x0008;
pub const MF_SEPARATOR: u32 = 0x0800;
pub const TPM_RIGHTBUTTON: u32 = 0x0002;
pub const TPM_RETURNCMD: u32 = 0x0100;

// ---- tray (Shell_NotifyIconW) ---------------------------------------------
pub const NIM_ADD: u32 = 0;
pub const NIM_DELETE: u32 = 2;
pub const NIF_MESSAGE: u32 = 0x0001;
pub const NIF_ICON: u32 = 0x0002;
pub const NIF_TIP: u32 = 0x0004;
pub const IDI_APPLICATION: *const u16 = 32512 as *const u16;

/// x64 layout, 976 bytes (`NOTIFYICONDATAW` current version); `#[repr(C)]`
/// reproduces the C padding (4 after `cb_size`, 4 after `u_callback_message`).
#[repr(C)]
pub struct NotifyIconDataW {
    pub cb_size: u32,
    pub h_wnd: Hwnd,
    pub u_id: u32,
    pub u_flags: u32,
    pub u_callback_message: u32,
    pub h_icon: Handle,
    pub sz_tip: [u16; 128],
    pub dw_state: u32,
    pub dw_state_mask: u32,
    pub sz_info: [u16; 256],
    pub u_version: u32,
    pub sz_info_title: [u16; 64],
    pub dw_info_flags: u32,
    pub guid_item: [u8; 16],
    pub h_balloon_icon: Handle,
}

#[repr(C)]
pub struct MinMaxInfo {
    pub pt_reserved: Point,
    pub pt_max_size: Point,
    pub pt_max_position: Point,
    pub pt_min_track_size: Point,
    pub pt_max_track_size: Point,
}

// ---- drawing --------------------------------------------------------------
pub const DT_LEFT: u32 = 0x0000;
pub const DT_CENTER: u32 = 0x0001;
pub const DT_RIGHT: u32 = 0x0002;
pub const DT_VCENTER: u32 = 0x0004;
pub const DT_SINGLELINE: u32 = 0x0020;
pub const DT_NOPREFIX: u32 = 0x0800;
pub const DT_END_ELLIPSIS: u32 = 0x8000;
pub const DT_CALCRECT: u32 = 0x0400;
pub const TRANSPARENT: i32 = 1;
pub const SRCCOPY: u32 = 0x00CC_0020;
pub const PS_SOLID: i32 = 0;
pub const NULL_PEN: i32 = 8;
pub const NULL_BRUSH: i32 = 5;
pub const DEFAULT_CHARSET: u32 = 1;
pub const CLEARTYPE_QUALITY: u32 = 5;
pub const FW_NORMAL: i32 = 400;
pub const FW_SEMIBOLD: i32 = 600;
pub const FW_BOLD: i32 = 700;
pub const IDC_ARROW: *const u16 = 32512 as *const u16;

// ---- SetWindowPos ---------------------------------------------------------
pub const SWP_NOZORDER: u32 = 0x0004;
pub const SWP_NOACTIVATE: u32 = 0x0010;

/// Per-monitor-v2 DPI awareness context (Win10 1703+).
pub const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;

// ---- TEMPORARY diagnostics (remove before commit) -------------------------
/// Set while a modal message box is up, so both window procedures can log what
/// reaches them during that window.
pub static IN_PROMPT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn dbg_log(msg: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("dialog-debug.log")
    {
        let _ = writeln!(
            f,
            "{:>8.3}s {msg}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64() % 1000.0)
                .unwrap_or(0.0)
        );
    }
}

/// COLORREF is 0x00BBGGRR.
pub const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

/// UTF-16, NUL-terminated (for APIs taking LPCWSTR).
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// UTF-16 without the NUL (for DrawTextW, which takes an explicit length).
pub fn wide_n(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

#[link(name = "kernel32")]
extern "system" {
    pub fn GetModuleHandleW(lpModuleName: *const u16) -> Handle;
    pub fn LoadLibraryW(lpLibFileName: *const u16) -> Handle;
    pub fn GetProcAddress(hModule: Handle, lpProcName: *const u8) -> *const c_void;
    pub fn PeekNamedPipe(
        hNamedPipe: Handle,
        lpBuffer: *mut c_void,
        nBufferSize: u32,
        lpBytesRead: *mut u32,
        lpTotalBytesAvail: *mut u32,
        lpBytesLeftThisMessage: *mut u32,
    ) -> i32;
}

/// Client-side peek: bytes waiting on the pipe without reading them. Same
/// role as the agent's `pipe::bytes_available` — a pending blocking read
/// would stall this end's own writes, so the session loop peeks and only
/// reads when a frame has started arriving.
pub fn pipe_bytes_available(pipe: &std::fs::File) -> std::io::Result<u32> {
    use std::os::windows::io::AsRawHandle;
    let mut avail: u32 = 0;
    let ok = unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle() as Handle,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut avail,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(avail)
}

#[link(name = "shell32")]
extern "system" {
    pub fn Shell_NotifyIconW(dwMessage: u32, lpData: *mut NotifyIconDataW) -> i32;
}

/// Round the window corners on Windows 11 (`DWMWA_WINDOW_CORNER_PREFERENCE`).
/// `libdwmapi.a` does not ship with the GNU toolchain, so resolve
/// `DwmSetWindowAttribute` at runtime; silently a no-op where unavailable.
pub fn try_round_corners(hwnd: Hwnd) {
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWCP_ROUND: u32 = 2;
    type DwmSetWindowAttributeFn = unsafe extern "system" fn(Hwnd, u32, *const c_void, u32) -> i32;
    unsafe {
        let lib = LoadLibraryW(wide("dwmapi.dll").as_ptr());
        if lib == 0 {
            return;
        }
        let p = GetProcAddress(lib, c"DwmSetWindowAttribute".as_ptr().cast());
        if p.is_null() {
            return;
        }
        let f: DwmSetWindowAttributeFn = std::mem::transmute(p);
        let pref = DWMWCP_ROUND;
        f(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&pref as *const u32).cast(),
            4,
        );
    }
}

#[link(name = "user32")]
extern "system" {
    pub fn RegisterClassExW(lpwcx: *const WndClassExW) -> u16;
    pub fn CreateWindowExW(
        dwExStyle: u32,
        lpClassName: *const u16,
        lpWindowName: *const u16,
        dwStyle: u32,
        x: i32,
        y: i32,
        nWidth: i32,
        nHeight: i32,
        hWndParent: Hwnd,
        hMenu: Handle,
        hInstance: Handle,
        lpParam: *const c_void,
    ) -> Hwnd;
    pub fn DefWindowProcW(hWnd: Hwnd, msg: u32, wParam: usize, lParam: isize) -> isize;
    pub fn GetMessageW(lpMsg: *mut Msg, hWnd: Hwnd, wMsgFilterMin: u32, wMsgFilterMax: u32) -> i32;
    pub fn TranslateMessage(lpMsg: *const Msg) -> i32;
    pub fn DispatchMessageW(lpMsg: *const Msg) -> isize;
    pub fn PostQuitMessage(nExitCode: i32);
    pub fn PostMessageW(hWnd: Hwnd, msg: u32, wParam: usize, lParam: isize) -> i32;
    pub fn ShowWindow(hWnd: Hwnd, nCmdShow: i32) -> i32;
    pub fn InvalidateRect(hWnd: Hwnd, lpRect: *const Rect, bErase: i32) -> i32;
    pub fn BeginPaint(hWnd: Hwnd, lpPaint: *mut PaintStruct) -> Hdc;
    pub fn EndPaint(hWnd: Hwnd, lpPaint: *const PaintStruct) -> i32;
    pub fn GetClientRect(hWnd: Hwnd, lpRect: *mut Rect) -> i32;
    pub fn FillRect(hdc: Hdc, lprc: *const Rect, hbr: Handle) -> i32;
    pub fn DrawTextW(
        hdc: Hdc,
        lpchText: *const u16,
        cchText: i32,
        lprc: *mut Rect,
        format: u32,
    ) -> i32;
    pub fn LoadCursorW(hInstance: Handle, lpCursorName: *const u16) -> Handle;
    pub fn SetWindowPos(
        hWnd: Hwnd,
        hWndInsertAfter: Hwnd,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        uFlags: u32,
    ) -> i32;
    pub fn GetDpiForWindow(hWnd: Hwnd) -> u32;
    pub fn SetProcessDpiAwarenessContext(value: isize) -> i32;
    pub fn DestroyWindow(hWnd: Hwnd) -> i32;
    pub fn GetWindowRect(hWnd: Hwnd, lpRect: *mut Rect) -> i32;
    pub fn SetLayeredWindowAttributes(hWnd: Hwnd, crKey: u32, bAlpha: u8, dwFlags: u32) -> i32;
    pub fn IsWindowVisible(hWnd: Hwnd) -> i32;
    pub fn SetForegroundWindow(hWnd: Hwnd) -> i32;
    pub fn GetCursorPos(lpPoint: *mut Point) -> i32;
    pub fn ClientToScreen(hWnd: Hwnd, lpPoint: *mut Point) -> i32;
    pub fn SetCapture(hWnd: Hwnd) -> Hwnd;
    pub fn ReleaseCapture() -> i32;
    pub fn MessageBoxW(hWnd: Hwnd, lpText: *const u16, lpCaption: *const u16, uType: u32) -> i32;
    pub fn LoadIconW(hInstance: Handle, lpIconName: *const u16) -> Handle;
    pub fn CreatePopupMenu() -> Handle;
    pub fn AppendMenuW(hMenu: Handle, uFlags: u32, uIDNewItem: usize, lpNewItem: *const u16)
        -> i32;
    pub fn TrackPopupMenu(
        hMenu: Handle,
        uFlags: u32,
        x: i32,
        y: i32,
        nReserved: i32,
        hWnd: Hwnd,
        prcRect: *const Rect,
    ) -> i32;
    pub fn DestroyMenu(hMenu: Handle) -> i32;

    // ---- dialog: child controls, modality, keyboard navigation ----
    pub fn SendMessageW(hWnd: Hwnd, msg: u32, wParam: usize, lParam: isize) -> isize;
    pub fn SetWindowTextW(hWnd: Hwnd, lpString: *const u16) -> i32;
    pub fn GetWindowTextW(hWnd: Hwnd, lpString: *mut u16, nMaxCount: i32) -> i32;
    pub fn GetWindowTextLengthW(hWnd: Hwnd) -> i32;
    pub fn EnableWindow(hWnd: Hwnd, bEnable: i32) -> i32;
    pub fn SetFocus(hWnd: Hwnd) -> Hwnd;
    /// Gives the modal loop tab/arrow navigation between the edit controls.
    pub fn IsDialogMessageW(hDlg: Hwnd, lpMsg: *mut Msg) -> i32;
    pub fn GetDlgCtrlID(hWnd: Hwnd) -> i32;
    pub fn ScreenToClient(hWnd: Hwnd, lpPoint: *mut Point) -> i32;
}

#[link(name = "gdi32")]
extern "system" {
    pub fn CreateSolidBrush(color: u32) -> Handle;
    pub fn CreatePen(iStyle: i32, cWidth: i32, color: u32) -> Handle;
    pub fn GetStockObject(i: i32) -> Handle;
    pub fn SelectObject(hdc: Hdc, h: Handle) -> Handle;
    pub fn DeleteObject(ho: Handle) -> i32;
    pub fn CreateCompatibleDC(hdc: Hdc) -> Hdc;
    pub fn CreateCompatibleBitmap(hdc: Hdc, cx: i32, cy: i32) -> Handle;
    pub fn DeleteDC(hdc: Hdc) -> i32;
    pub fn BitBlt(
        hdc: Hdc,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        hdcSrc: Hdc,
        x1: i32,
        y1: i32,
        rop: u32,
    ) -> i32;
    pub fn RoundRect(
        hdc: Hdc,
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
        width: i32,
        height: i32,
    ) -> i32;
    pub fn Ellipse(hdc: Hdc, left: i32, top: i32, right: i32, bottom: i32) -> i32;
    pub fn Polyline(hdc: Hdc, apt: *const Point, cpt: i32) -> i32;
    pub fn SetTextColor(hdc: Hdc, color: u32) -> u32;
    pub fn SetBkMode(hdc: Hdc, mode: i32) -> i32;
    pub fn SetBkColor(hdc: Hdc, color: u32) -> u32;
    pub fn CreateFontW(
        cHeight: i32,
        cWidth: i32,
        cEscapement: i32,
        cOrientation: i32,
        cWeight: i32,
        bItalic: u32,
        bUnderline: u32,
        bStrikeOut: u32,
        iCharSet: u32,
        iOutPrecision: u32,
        iClipPrecision: u32,
        iQuality: u32,
        iPitchAndFamily: u32,
        pszFaceName: *const u16,
    ) -> Handle;
}
