//! The add/edit target dialog — a modal Win32 window over the widget.
//!
//! Same hand-rolled posture as the rest of the shell: real `EDIT` child
//! controls (so text editing, selection, IME and clipboard come from the OS
//! for free) hosted in a window that paints its own dark chrome, with the tag
//! and port chips drawn and hit-tested exactly like the main window's filter
//! chips. Buttons are `BS_OWNERDRAW` so nothing renders in the system's light
//! button style against the widget palette.
//!
//! Deliberate deviation from the C# `AddTargetWindow`: that one is *non-modal*
//! with click-outside-to-close. Here the dialog is modal (parent disabled,
//! nested message loop) — the widget's worker keeps publishing and the main
//! window keeps repainting underneath, because the nested loop still pumps the
//! thread's messages. The unsaved-changes prompt is kept; it now fires on an
//! explicit close instead of on deactivation.
//!
//! All parsing lives in [`crate::form`] — this file only moves strings between
//! `EDIT` controls and a [`TargetForm`].

use std::cell::RefCell;
use std::ptr;

use crate::form::{TargetForm, PRESET_PORTS, PRESET_TAGS};
use crate::paint::*;
use crate::win32::*;

/// What the user did with the dialog.
// The size gap between the variants is real but irrelevant: exactly one
// `Outcome` exists per dialog, on the stack, at human speed.
#[allow(clippy::large_enum_variant)]
pub enum Outcome {
    /// SAVE / UPDATE — the form as edited.
    Save(TargetForm),
    /// DELETE (edit mode only), already confirmed.
    Delete,
}

// ---- control ids ----------------------------------------------------------
// Deliberately above 2: `IsDialogMessageW` synthesises `WM_COMMAND` with
// IDOK (1) on Enter and IDCANCEL (2) on Escape, which must not collide with a
// real control's id.
const ID_LABEL: usize = 101;
const ID_HOST: usize = 102;
const ID_OWNER: usize = 103;
const ID_CUSTOM: usize = 104;
const ID_PORTS: usize = 105;
const ID_CHECKS: usize = 106;
const ID_SAVE: usize = 110;
const ID_CANCEL: usize = 111;
const ID_DELETE: usize = 112;
const IDOK: usize = 1;
const IDCANCEL_CMD: usize = 2;

// ---- layout, in 96-dpi units ----------------------------------------------
const DLG_W: i32 = 430;
const PAD: i32 = 16;
const TITLE_H: i32 = 38;
const LABEL_H: i32 = 15;
const FIELD_H: i32 = 24;
const CHIP_H: i32 = 20;
const ROW_GAP: i32 = 10;
const CHECKS_H: i32 = 74;
const BUTTON_H: i32 = 28;

/// What a click in the painted (non-control) area can hit.
#[derive(Clone)]
enum Hit {
    Tag(String),
    Port(u16),
}

struct DialogState {
    form: TargetForm,
    initial: String,
    outcome: Option<Outcome>,
    /// Set in `WM_DESTROY` to end the nested message loop.
    done: bool,
    /// Child control handles, in id order.
    edits: Vec<(usize, Hwnd)>,
    font: Handle,
    font_bold: Handle,
    /// Brushes returned from `WM_CTLCOLOR*`; owned here so they outlive the
    /// message (returning a freed brush paints garbage).
    field_brush: Handle,
    back_brush: Handle,
    hits: Vec<(Rect, Hit)>,
    scale: f32,
    /// True while one of our own message boxes is up, so the nested loop
    /// doesn't treat the resulting focus change as anything.
    in_prompt: bool,
}

thread_local! {
    /// The dialog is modal and UI-thread-only, so one slot is enough — no
    /// window-extra-bytes round trip needed to find our state from `wndproc`.
    static STATE: RefCell<Option<DialogState>> = const { RefCell::new(None) };
}

/// Y offset of each row, derived once so paint and control placement can't
/// drift apart.
struct Layout {
    label_y: i32,
    host_y: i32,
    owner_y: i32,
    tags_y: i32,
    tag_rows: i32,
    custom_y: i32,
    ports_y: i32,
    port_chips_y: i32,
    checks_y: i32,
    buttons_y: i32,
    height: i32,
}

/// Chips wrap to the dialog width; the row count feeds back into the height,
/// so this is computed before the window exists (with a nominal chip width —
/// the painter measures for real, but the preset list is fixed so the wrap
/// point is stable).
fn layout() -> Layout {
    let field_row = LABEL_H + FIELD_H + ROW_GAP;
    let mut y = TITLE_H + ROW_GAP;
    let label_y = y;
    y += field_row;
    let host_y = y;
    y += field_row;
    let owner_y = y;
    y += field_row;

    let tags_y = y;
    // 14 preset chips at ~64 px average wrap to 3 rows inside 430 - 2*16.
    let tag_rows = 3;
    y += LABEL_H + tag_rows * (CHIP_H + 4) + ROW_GAP;

    let custom_y = y;
    y += field_row;
    let ports_y = y;
    y += LABEL_H + FIELD_H + 6;
    let port_chips_y = y;
    y += CHIP_H + ROW_GAP;
    let checks_y = y;
    y += LABEL_H + CHECKS_H + ROW_GAP + 4;
    let buttons_y = y;
    y += BUTTON_H + PAD;

    Layout {
        label_y,
        host_y,
        owner_y,
        tags_y,
        tag_rows,
        custom_y,
        ports_y,
        port_chips_y,
        checks_y,
        buttons_y,
        height: y,
    }
}

/// Open the dialog modally over `parent`. Returns `None` if the user cancelled
/// (or the window could not be created).
pub fn open(parent: Hwnd, form: TargetForm, scale: f32) -> Option<Outcome> {
    unsafe {
        let class_name = wide("PingyTargetDialog");
        register_class(&class_name);

        let lay = layout();
        let sc = |v: i32| (v as f32 * scale).round() as i32;
        let (w, h) = (sc(DLG_W), sc(lay.height));

        // Centre on the parent.
        let mut pr = Rect::default();
        GetWindowRect(parent, &mut pr);
        let x = pr.left + (pr.width() - w) / 2;
        let y = pr.top + (pr.height() - h) / 2;

        let initial = form.fingerprint();
        STATE.with(|s| {
            *s.borrow_mut() = Some(DialogState {
                form,
                initial,
                outcome: None,
                done: false,
                edits: Vec::new(),
                font: 0,
                font_bold: 0,
                field_brush: CreateSolidBrush(FIELD_BG),
                back_brush: CreateSolidBrush(BG),
                hits: Vec::new(),
                scale,
                in_prompt: false,
            })
        });

        let title = wide("Pingy — target");
        let hwnd = CreateWindowExW(
            WS_EX_DLGMODALFRAME | WS_EX_CONTROLPARENT,
            class_name.as_ptr(),
            title.as_ptr(),
            // Frameless like the main window (the dialog paints its own title
            // strip, which doubles as the drag handle) but still a real popup
            // with a system menu so Alt+F4 closes it.
            WS_POPUP | WS_SYSMENU | WS_CLIPCHILDREN,
            x,
            y,
            w,
            h,
            parent,
            0,
            GetModuleHandleW(ptr::null()),
            ptr::null(),
        );
        if hwnd == 0 {
            STATE.with(|s| *s.borrow_mut() = None);
            return None;
        }

        try_round_corners(hwnd);
        EnableWindow(parent, 0); // modality
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);

        // Nested modal loop. `IsDialogMessageW` gives Tab/arrow navigation
        // between the edits plus Enter→IDOK / Esc→IDCANCEL for free.
        let mut msg = Msg {
            hwnd: 0,
            message: 0,
            w_param: 0,
            l_param: 0,
            time: 0,
            pt: Point::default(),
            l_private: 0,
        };
        loop {
            let got = GetMessageW(&mut msg, 0, 0, 0);
            if got <= 0 {
                // WM_QUIT arrived (tray Exit) — put it back for the main loop
                // and tear the dialog down.
                PostQuitMessage(0);
                DestroyWindow(hwnd);
                break;
            }
            if IsDialogMessageW(hwnd, &mut msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if STATE.with(|s| s.borrow().as_ref().is_none_or(|st| st.done)) {
                break;
            }
        }

        EnableWindow(parent, 1);
        SetForegroundWindow(parent);
        STATE
            .with(|s| s.borrow_mut().take())
            .and_then(|st| st.outcome)
    }
}

unsafe fn register_class(class_name: &[u16]) {
    // Registering twice is harmless (the second call fails with
    // ERROR_CLASS_ALREADY_EXISTS), which is exactly the "register on first
    // open" behaviour we want without a `Once`.
    let wc = WndClassExW {
        cb_size: std::mem::size_of::<WndClassExW>() as u32,
        style: 0,
        lpfn_wnd_proc: dlgproc,
        cb_cls_extra: 0,
        cb_wnd_extra: 0,
        h_instance: GetModuleHandleW(ptr::null()),
        h_icon: 0,
        h_cursor: LoadCursorW(0, IDC_ARROW),
        hbr_background: 0,
        lpsz_menu_name: ptr::null(),
        lpsz_class_name: class_name.as_ptr(),
        h_icon_sm: 0,
    };
    RegisterClassExW(&wc);
}

// ---- child controls --------------------------------------------------------

unsafe fn create_controls(hwnd: Hwnd) {
    let (scale, form_snapshot) = STATE.with(|s| {
        let st = s.borrow();
        let st = st.as_ref().expect("state set before the window exists");
        (st.scale, st.form.clone())
    });
    let sc = |v: i32| (v as f32 * scale).round() as i32;
    let lay = layout();
    let hinst = GetModuleHandleW(ptr::null());

    // One font for every control, sized like the card body text.
    let face = wide("Segoe UI");
    let font = CreateFontW(
        -sc(13),
        0,
        0,
        0,
        FW_NORMAL,
        0,
        0,
        0,
        DEFAULT_CHARSET,
        0,
        0,
        CLEARTYPE_QUALITY,
        0,
        face.as_ptr(),
    );
    let font_bold = CreateFontW(
        -sc(13),
        0,
        0,
        0,
        FW_SEMIBOLD,
        0,
        0,
        0,
        DEFAULT_CHARSET,
        0,
        0,
        CLEARTYPE_QUALITY,
        0,
        face.as_ptr(),
    );

    let edit_class = wide("EDIT");
    let button_class = wide("BUTTON");
    let x = sc(PAD);
    let w = sc(DLG_W - 2 * PAD);

    let mut edits: Vec<(usize, Hwnd)> = Vec::new();
    let mut edit = |id: usize, y: i32, height: i32, extra: u32, text: &str| {
        let t = wide(text);
        let h = CreateWindowExW(
            0,
            edit_class.as_ptr(),
            t.as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_AUTOHSCROLL | extra,
            x,
            sc(y + LABEL_H),
            w,
            sc(height),
            hwnd,
            id as Handle,
            hinst,
            ptr::null(),
        );
        SendMessageW(h, WM_SETFONT, font as usize, 1);
        edits.push((id, h));
    };

    edit(ID_LABEL, lay.label_y, FIELD_H, 0, &form_snapshot.label);
    edit(ID_HOST, lay.host_y, FIELD_H, 0, &form_snapshot.host);
    edit(ID_OWNER, lay.owner_y, FIELD_H, 0, &form_snapshot.owner);
    edit(
        ID_CUSTOM,
        lay.custom_y,
        FIELD_H,
        0,
        &form_snapshot.custom_tags,
    );
    edit(ID_PORTS, lay.ports_y, FIELD_H, 0, &form_snapshot.ports);
    edit(
        ID_CHECKS,
        lay.checks_y,
        CHECKS_H,
        ES_MULTILINE | ES_WANTRETURN | WS_VSCROLL,
        &form_snapshot.checks,
    );

    // Buttons, right-aligned; DELETE sits on the left in edit mode.
    let by = sc(lay.buttons_y);
    let bh = sc(BUTTON_H);
    let bw = sc(96);
    let gap = sc(8);
    let right = sc(DLG_W - PAD);
    let button = |id: usize, bx: i32, text: &str| {
        let t = wide(text);
        let h = CreateWindowExW(
            0,
            button_class.as_ptr(),
            t.as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_OWNERDRAW,
            bx,
            by,
            bw,
            bh,
            hwnd,
            id as Handle,
            hinst,
            ptr::null(),
        );
        SendMessageW(h, WM_SETFONT, font_bold as usize, 1);
    };
    button(
        ID_SAVE,
        right - bw,
        if form_snapshot.is_editing() {
            "UPDATE"
        } else {
            "ADD"
        },
    );
    button(ID_CANCEL, right - 2 * bw - gap, "CANCEL");
    if form_snapshot.is_editing() {
        button(ID_DELETE, x, "DELETE");
    }

    STATE.with(|s| {
        if let Some(st) = s.borrow_mut().as_mut() {
            st.edits = edits;
            st.font = font;
            st.font_bold = font_bold;
        }
    });

    // Focus the field the user is most likely to type in first.
    let focus_id = if form_snapshot.is_editing() {
        ID_LABEL
    } else {
        ID_HOST
    };
    if let Some(h) = control(hwnd, focus_id) {
        SetFocus(h);
        SendMessageW(h, EM_SETSEL, 0, -1);
    }
}

fn control(_hwnd: Hwnd, id: usize) -> Option<Hwnd> {
    STATE.with(|s| {
        s.borrow()
            .as_ref()?
            .edits
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, h)| *h)
    })
}

unsafe fn control_text(h: Hwnd) -> String {
    let len = GetWindowTextLengthW(h);
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len as usize + 1];
    let got = GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32);
    String::from_utf16_lossy(&buf[..got.max(0) as usize])
}

/// Pull every `EDIT` back into the form. Called before any decision that reads
/// the form (save, or the unsaved-changes check) — the controls are the source
/// of truth for text while the dialog is open; the chips live in the form.
unsafe fn sync_form_from_controls(hwnd: Hwnd) {
    let values: Vec<(usize, String)> = STATE
        .with(|s| {
            s.borrow()
                .as_ref()
                .map(|st| st.edits.clone())
                .unwrap_or_default()
        })
        .into_iter()
        .map(|(id, h)| (id, control_text(h)))
        .collect();
    let _ = hwnd;

    STATE.with(|s| {
        let mut b = s.borrow_mut();
        let Some(st) = b.as_mut() else { return };
        for (id, text) in values {
            match id {
                ID_LABEL => st.form.label = text,
                ID_HOST => st.form.host = text,
                ID_OWNER => st.form.owner = text,
                ID_CUSTOM => st.form.custom_tags = text,
                ID_PORTS => st.form.ports = text,
                ID_CHECKS => st.form.checks = text,
                _ => {}
            }
        }
    });
}

// ---- painting --------------------------------------------------------------

unsafe fn paint_dialog(hdc: Hdc, client: Rect) {
    let (form, scale) = STATE.with(|s| {
        let b = s.borrow();
        let st = b.as_ref().expect("painting a live dialog");
        (st.form.clone(), st.scale)
    });
    let p = Painter { hdc, scale };
    SetBkMode(hdc, TRANSPARENT);
    p.fill(client, BG);

    let f_title = p.font(16, FW_BOLD);
    let f_label = p.font(10, FW_SEMIBOLD);
    let f_chip = p.font(11, FW_NORMAL);

    let lay = layout();
    let x = p.sc(PAD);
    let w = p.sc(DLG_W - 2 * PAD);
    let mut hits: Vec<(Rect, Hit)> = Vec::new();

    // Title strip (also the drag handle — see WM_NCHITTEST).
    p.text(
        if form.is_editing() {
            "EDIT TARGET"
        } else {
            "ADD TARGET"
        },
        Rect::new(x, 0, client.right - x, p.sc(TITLE_H)),
        f_title,
        TEXT,
        DT_LEFT | DT_VCENTER,
    );

    // Field captions. The controls themselves sit LABEL_H below each y.
    let caption = |text: &str, y: i32| {
        p.text(
            text,
            Rect::new(x, p.sc(y), x + w, p.sc(y + LABEL_H)),
            f_label,
            DIM,
            DT_LEFT | DT_VCENTER,
        );
    };
    caption("LABEL", lay.label_y);
    caption("HOST  (required)", lay.host_y);
    caption("OWNER", lay.owner_y);
    caption("TAGS", lay.tags_y);
    caption("CUSTOM TAGS  (comma separated)", lay.custom_y);
    caption("PORTS  (80, 443:api)", lay.ports_y);
    caption(
        "PORT CHECKS  (<port> http|https [/path] [status=NNN] [insecure])",
        lay.checks_y,
    );

    // Tag chips — same look and toggle semantics as the filter chips.
    {
        let mut cx = x;
        let mut cy = p.sc(lay.tags_y + LABEL_H);
        let row_h = p.sc(CHIP_H + 4);
        let max_rows = lay.tag_rows;
        let mut row = 0;
        for tag in PRESET_TAGS {
            let cw = p.measure(tag, f_chip) + p.sc(16);
            if cx + cw > x + w && row + 1 < max_rows {
                row += 1;
                cx = x;
                cy += row_h;
            }
            let r = Rect::new(cx, cy, cx + cw, cy + p.sc(CHIP_H));
            let selected = form.selected.iter().any(|t| t == tag);
            if selected {
                p.round_rect(r, p.sc(10), ACCENT, None);
                p.text(tag, r, f_chip, BG, DT_CENTER | DT_VCENTER);
            } else {
                p.round_rect(r, p.sc(10), CARD_BG, Some(CARD_BORDER));
                p.text(tag, r, f_chip, DIM, DT_CENTER | DT_VCENTER);
            }
            hits.push((r, Hit::Tag(tag.to_string())));
            cx = r.right + p.sc(6);
        }
    }

    // Port quick-add chips.
    {
        let mut cx = x;
        let cy = p.sc(lay.port_chips_y);
        for port in PRESET_PORTS {
            let text = port.to_string();
            let cw = p.measure(&text, f_chip) + p.sc(16);
            let r = Rect::new(cx, cy, cx + cw, cy + p.sc(CHIP_H));
            p.round_rect(r, p.sc(10), CARD_BG, Some(CARD_BORDER));
            p.text(&text, r, f_chip, DIM, DT_CENTER | DT_VCENTER);
            hits.push((r, Hit::Port(port)));
            cx = r.right + p.sc(6);
        }
    }

    STATE.with(|s| {
        if let Some(st) = s.borrow_mut().as_mut() {
            st.hits = hits;
        }
    });

    DeleteObject(f_title);
    DeleteObject(f_label);
    DeleteObject(f_chip);
}

/// Owner-draw a push button in the widget palette.
unsafe fn draw_button(di: &DrawItemStruct) {
    let scale = STATE.with(|s| s.borrow().as_ref().map(|st| st.scale).unwrap_or(1.0));
    let p = Painter { hdc: di.hdc, scale };
    let pressed = di.item_state & ODS_SELECTED != 0;
    let focused = di.item_state & ODS_FOCUS != 0;

    let (fill, border, text_color) = match di.ctl_id as usize {
        ID_SAVE => (
            if pressed { CARD_BORDER } else { ACCENT },
            None,
            if pressed { ACCENT } else { BG },
        ),
        ID_DELETE => (
            if pressed { DANGER } else { CARD_BG },
            Some(DANGER),
            if pressed { BG } else { DANGER },
        ),
        _ => (
            if pressed { CARD_BORDER } else { CARD_BG },
            Some(CARD_BORDER),
            TEXT,
        ),
    };

    SetBkMode(di.hdc, TRANSPARENT);
    p.round_rect(di.rc_item, p.sc(6), fill, border);
    if focused {
        p.outline(di.rc_item, p.sc(6), ACCENT, p.sc(1).max(1));
    }

    let text = {
        let len = GetWindowTextLengthW(di.hwnd_item);
        let mut buf = vec![0u16; len.max(0) as usize + 1];
        let got = GetWindowTextW(di.hwnd_item, buf.as_mut_ptr(), buf.len() as i32);
        String::from_utf16_lossy(&buf[..got.max(0) as usize])
    };
    let f = p.font(12, FW_SEMIBOLD);
    p.text(&text, di.rc_item, f, text_color, DT_CENTER | DT_VCENTER);
    DeleteObject(f);
}

// ---- commands --------------------------------------------------------------

/// SAVE / UPDATE. Refuses (and focuses HOST) when the required field is empty,
/// matching the C# `TrySave` contract.
unsafe fn try_save(hwnd: Hwnd) -> bool {
    sync_form_from_controls(hwnd);
    let valid = STATE.with(|s| {
        s.borrow()
            .as_ref()
            .map(|st| st.form.is_valid())
            .unwrap_or(false)
    });
    if !valid {
        if let Some(h) = control(hwnd, ID_HOST) {
            SetFocus(h);
        }
        return false;
    }
    STATE.with(|s| {
        if let Some(st) = s.borrow_mut().as_mut() {
            st.outcome = Some(Outcome::Save(st.form.clone()));
        }
    });
    DestroyWindow(hwnd);
    true
}

unsafe fn try_delete(hwnd: Hwnd) {
    sync_form_from_controls(hwnd);
    let name = STATE
        .with(|s| {
            let b = s.borrow();
            let st = b.as_ref()?;
            let label = st.form.label.trim();
            Some(if label.is_empty() {
                st.form.host.trim().to_string()
            } else {
                label.to_string()
            })
        })
        .unwrap_or_default();

    let text = wide(&format!("Delete target '{name}'?"));
    let caption = wide("Confirm delete");
    let answer = prompt(hwnd, &text, &caption, MB_YESNO | MB_ICONWARNING);
    if answer != IDYES {
        return;
    }
    STATE.with(|s| {
        if let Some(st) = s.borrow_mut().as_mut() {
            st.outcome = Some(Outcome::Delete);
        }
    });
    DestroyWindow(hwnd);
}

/// A message box that flags the dialog as prompting for its duration.
unsafe fn prompt(hwnd: Hwnd, text: &[u16], caption: &[u16], flags: u32) -> i32 {
    STATE.with(|s| {
        if let Some(st) = s.borrow_mut().as_mut() {
            st.in_prompt = true;
        }
    });
    IN_PROMPT.store(true, std::sync::atomic::Ordering::SeqCst);
    dbg_log(&format!("prompt OPEN owner={hwnd} flags=0x{flags:X}"));
    let t0 = std::time::Instant::now();
    let r = MessageBoxW(hwnd, text.as_ptr(), caption.as_ptr(), flags);
    dbg_log(&format!("prompt CLOSED -> {r} after {:?}", t0.elapsed()));
    IN_PROMPT.store(false, std::sync::atomic::Ordering::SeqCst);
    STATE.with(|s| {
        if let Some(st) = s.borrow_mut().as_mut() {
            st.in_prompt = false;
        }
    });
    r
}

/// Close path: if anything was edited, offer Save / Discard / keep editing
/// (the C# unsaved-changes prompt).
unsafe fn try_cancel(hwnd: Hwnd) {
    sync_form_from_controls(hwnd);
    let dirty = STATE.with(|s| {
        s.borrow()
            .as_ref()
            .map(|st| st.form.fingerprint() != st.initial)
            .unwrap_or(false)
    });
    if !dirty {
        DestroyWindow(hwnd);
        return;
    }

    let text = wide("You have unsaved changes. Save them?");
    let caption = wide("Unsaved changes");
    match prompt(hwnd, &text, &caption, MB_YESNOCANCEL | MB_ICONQUESTION) {
        IDYES => {
            if !try_save(hwnd) {
                SetForegroundWindow(hwnd); // incomplete input — keep editing
            }
        }
        IDNO => {
            DestroyWindow(hwnd);
        }
        _ => {
            SetForegroundWindow(hwnd);
        }
    }
}

// ---- window procedure ------------------------------------------------------

unsafe extern "system" fn dlgproc(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize {
    if IN_PROMPT.load(std::sync::atomic::Ordering::SeqCst) {
        dbg_log(&format!(
            "  DLG msg=0x{msg:04X} w=0x{wparam:X} l=0x{lparam:X}"
        ));
    }
    match msg {
        WM_CREATE => {
            create_controls(hwnd);
            0
        }
        WM_PAINT => {
            let mut ps = PaintStruct {
                hdc: 0,
                f_erase: 0,
                rc_paint: Rect::default(),
                f_restore: 0,
                f_inc_update: 0,
                rgb_reserved: [0; 32],
            };
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut client = Rect::default();
            GetClientRect(hwnd, &mut client);

            let mem = CreateCompatibleDC(hdc);
            let bmp = CreateCompatibleBitmap(hdc, client.width(), client.height());
            let old = SelectObject(mem, bmp);
            paint_dialog(mem, client);
            BitBlt(
                hdc,
                0,
                0,
                client.width(),
                client.height(),
                mem,
                0,
                0,
                SRCCOPY,
            );
            SelectObject(mem, old);
            DeleteObject(bmp);
            DeleteDC(mem);
            EndPaint(hwnd, &ps);
            0
        }
        WM_ERASEBKGND => 1,
        // Dark-theme the EDIT controls: text color, background color, and a
        // background brush that must stay alive past the return (it does —
        // the state owns it).
        WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC => {
            let hdc = wparam as Hdc;
            let is_edit = msg == WM_CTLCOLOREDIT;
            SetTextColor(hdc, if is_edit { TEXT } else { DIM });
            SetBkColor(hdc, if is_edit { FIELD_BG } else { BG });
            STATE.with(|s| {
                s.borrow()
                    .as_ref()
                    .map(|st| {
                        if is_edit {
                            st.field_brush
                        } else {
                            st.back_brush
                        }
                    })
                    .unwrap_or(0)
            })
        }
        WM_DRAWITEM => {
            let di = &*(lparam as *const DrawItemStruct);
            draw_button(di);
            1
        }
        WM_COMMAND => {
            match wparam & 0xFFFF {
                ID_SAVE | IDOK => {
                    try_save(hwnd);
                }
                ID_CANCEL | IDCANCEL_CMD => try_cancel(hwnd),
                ID_DELETE => try_delete(hwnd),
                _ => {}
            }
            0
        }
        WM_LBUTTONDOWN => {
            let x = (lparam & 0xFFFF) as u16 as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
            let hit = STATE.with(|s| {
                s.borrow().as_ref().and_then(|st| {
                    st.hits
                        .iter()
                        .find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
                        .map(|(_, h)| h.clone())
                })
            });
            match hit {
                Some(Hit::Tag(tag)) => {
                    STATE.with(|s| {
                        if let Some(st) = s.borrow_mut().as_mut() {
                            st.form.toggle_tag(&tag);
                        }
                    });
                    InvalidateRect(hwnd, ptr::null(), 0);
                }
                Some(Hit::Port(port)) => {
                    // The PORTS edit is the live value, so fold the current
                    // text in before appending, then push the result back.
                    sync_form_from_controls(hwnd);
                    let updated = STATE.with(|s| {
                        let mut b = s.borrow_mut();
                        let st = b.as_mut()?;
                        st.form.add_port_chip(port);
                        Some(st.form.ports.clone())
                    });
                    if let (Some(text), Some(h)) = (updated, control(hwnd, ID_PORTS)) {
                        SetWindowTextW(h, wide(&text).as_ptr());
                        SetFocus(h);
                        SendMessageW(h, EM_SETSEL, text.len(), text.len() as isize);
                    }
                }
                None => {}
            }
            0
        }
        // The title strip drags the dialog (it has no system title bar).
        WM_NCHITTEST => {
            let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
            let mut r = Rect::default();
            GetWindowRect(hwnd, &mut r);
            let scale = STATE.with(|s| s.borrow().as_ref().map(|st| st.scale).unwrap_or(1.0));
            if y < r.top + (TITLE_H as f32 * scale).round() as i32 {
                HTCAPTION
            } else {
                HTCLIENT
            }
        }
        WM_CLOSE => {
            try_cancel(hwnd);
            0
        }
        WM_DESTROY => {
            STATE.with(|s| {
                if let Some(st) = s.borrow_mut().as_mut() {
                    st.done = true;
                    for h in [st.font, st.font_bold, st.field_brush, st.back_brush] {
                        if h != 0 {
                            DeleteObject(h);
                        }
                    }
                    st.font = 0;
                    st.font_bold = 0;
                    st.field_brush = 0;
                    st.back_brush = 0;
                }
            });
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
