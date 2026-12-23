//! Keep native keyboard navigation and click-away handling. Draw only the rows.
use super::*;
use std::cell::RefCell;
use windows_sys::Win32::UI::{
    Controls::{DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODS_SELECTED, ODT_MENU},
    HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
};

const BG: u32 = 0x201b1c;
const FG: u32 = 0xfaf6f7;
const DIM: u32 = 0xaea1a4;
const RED: u32 = 0x847cff;

struct Row {
    id: usize,
    label: &'static str,
    key: String,
    glyph: &'static str,
    enabled: bool,
    color: u32,
}

struct Menu {
    rows: [Row; 5],
    dpi: i32,
    icon: HICON,
    accent: u32,
}

thread_local! {
    static CURRENT:RefCell<Option<Menu>>=const {RefCell::new(None)};
}

impl Menu {
    fn new(keys: [Binding; 4], s: &Status, dpi: i32, icon: HICON, accent: u32) -> Self {
        Self {
            dpi,
            icon,
            accent,
            rows: [
                Row {
                    id: 10,
                    label: "Открыть xivReplay",
                    key: String::new(),
                    glyph: "\u{e8a7}",
                    enabled: true,
                    color: accent,
                },
                Row {
                    id: 1,
                    label: "Сохранить откат",
                    key: keys[0].label(),
                    glyph: "\u{e74e}",
                    enabled: s.buffering && !s.saving_replay && (!s.recovering || s.buffered > 0.),
                    color: accent,
                },
                Row {
                    id: 11,
                    label: if s.buffering {
                        "Выключить откаты"
                    } else {
                        "Включить откаты"
                    },
                    key: String::new(),
                    glyph: "\u{e72c}",
                    enabled: !s.connecting,
                    color: if s.buffering { 0xaddc81 } else { accent },
                },
                Row {
                    id: 2,
                    label: if s.finishing {
                        "Завершаю запись…"
                    } else if s.recording {
                        "Остановить запись"
                    } else {
                        "Начать запись"
                    },
                    key: keys[1].label(),
                    glyph: if s.recording { "\u{e71a}" } else { "\u{e7c8}" },
                    enabled: !s.finishing && (!s.recovering || s.recording),
                    color: RED,
                },
                Row {
                    id: 12,
                    label: "Выход",
                    key: String::new(),
                    glyph: "\u{e7e8}",
                    enabled: true,
                    color: DIM,
                },
            ],
        }
    }
    fn px(&self, n: i32) -> i32 {
        (n * self.dpi + 48) / 96
    }
    fn height(&self, id: usize) -> i32 {
        self.px(if matches!(id, 10 | 12) { 36 } else { 28 })
    }

    unsafe fn draw(&self, row: &Row, dc: HDC, r: RECT, selected: bool) {
        let saved = SaveDC(dc);
        if saved == 0 {
            return;
        }
        let px = |n| self.px(n);
        fill(dc, &r, BG);
        let mut area = r;
        if row.id == 10 || row.id == 12 {
            let line = if row.id == 10 {
                area.bottom - px(3)
            } else {
                area.top + px(3)
            };
            fill(
                dc,
                &RECT {
                    left: r.left + px(14),
                    right: r.right - px(14),
                    top: line,
                    bottom: line + 1,
                },
                0x3e3638,
            );
            if row.id == 10 {
                area.bottom -= px(6);
            } else {
                area.top += px(6);
            }
        }
        let hover = selected && row.enabled;
        if hover {
            let highlight = (BG & 0xfcfcfc) / 4 * 3 + (self.accent & 0xfcfcfc) / 4;
            let brush = CreateSolidBrush(if row.id == 12 { 0x28213e } else { highlight });
            let old = SelectObject(dc, brush);
            SelectObject(dc, GetStockObject(NULL_PEN));
            RoundRect(
                dc,
                area.left + px(6),
                area.top + px(1),
                area.right - px(6),
                area.bottom - px(1),
                px(13),
                px(13),
            );
            SelectObject(dc, old);
            DeleteObject(brush);
        }
        let center = (area.top + area.bottom) / 2;
        let ink = if !row.enabled {
            0x756c70
        } else if row.id == 12 && hover {
            RED
        } else {
            FG
        };
        SetBkMode(dc, TRANSPARENT as i32);
        let text = |value: &str, rect: RECT, size: i32, color: u32, align: u32, glyph: bool| {
            let face = if glyph {
                "Segoe MDL2 Assets"
            } else {
                "Segoe UI"
            };
            let weight = if row.id == 10 && !glyph { 600 } else { 400 };
            let font = CreateFontW(
                -px(size),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                0,
                0,
                CLEARTYPE_QUALITY as u32,
                0,
                wide(face).as_ptr(),
            );
            let old = SelectObject(dc, font);
            SetTextColor(dc, color);
            DrawTextW(
                dc,
                wide(value).as_ptr(),
                -1,
                &mut { rect },
                align | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
            );
            SelectObject(dc, old);
            DeleteObject(font);
        };
        if row.id == 10 && !self.icon.is_null() {
            DrawIconEx(
                dc,
                area.left + px(11),
                center - px(9),
                self.icon,
                px(18),
                px(18),
                0,
                null_mut(),
                DI_NORMAL,
            );
        } else {
            text(
                row.glyph,
                RECT {
                    left: area.left + px(8),
                    right: area.left + px(30),
                    ..area
                },
                14,
                if row.enabled { row.color } else { ink },
                DT_CENTER,
                true,
            );
        }
        let key_left = area.right - px(106);
        text(
            row.label,
            RECT {
                left: area.left + px(36),
                right: if row.key.is_empty() {
                    area.right - px(16)
                } else {
                    key_left
                },
                ..area
            },
            if row.id == 10 { 14 } else { 13 },
            ink,
            DT_LEFT,
            false,
        );
        if !row.key.is_empty() {
            text(
                &row.key,
                RECT {
                    left: key_left,
                    right: area.right - px(10),
                    ..area
                },
                12,
                if !row.enabled {
                    ink
                } else if hover {
                    self.accent
                } else {
                    DIM
                },
                DT_RIGHT,
                false,
            );
        }
        RestoreDC(dc, saved);
    }
}

unsafe fn fill(dc: HDC, r: &RECT, color: u32) {
    let brush = CreateSolidBrush(color);
    FillRect(dc, r, brush);
    DeleteObject(brush);
}

pub(super) unsafe fn handle(msg: u32, lp: LPARAM) -> bool {
    CURRENT.with_borrow(|current| {
        let Some(menu) = current else { return false };
        if msg == WM_MEASUREITEM {
            let item = &mut *(lp as *mut MEASUREITEMSTRUCT);
            if item.CtlType != ODT_MENU {
                return false;
            }
            item.itemWidth = menu.px(284) as u32;
            item.itemHeight = menu.height(item.itemID as usize) as u32;
        } else {
            let item = &*(lp as *const DRAWITEMSTRUCT);
            if item.CtlType != ODT_MENU {
                return false;
            }
            let Some(row) = menu.rows.iter().find(|r| r.id == item.itemID as usize) else {
                return false;
            };
            menu.draw(
                row,
                item.hDC,
                item.rcItem,
                item.itemState & ODS_SELECTED != 0,
            );
        }
        true
    })
}

pub(super) unsafe fn show(
    owner: HWND,
    keys: [Binding; 4],
    s: Status,
    icon: HICON,
    accent: u32,
) -> usize {
    if CURRENT.with_borrow(Option::is_some) {
        return 0;
    }
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return 0;
    }
    let mut p = POINT::default();
    GetCursorPos(&mut p);
    let monitor = MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST);
    let (mut x, mut y) = (96, 96);
    let dpi = if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y) >= 0 {
        x
    } else {
        GetDpiForWindow(owner)
    }
    .max(96);
    let model = Menu::new(keys, &s, dpi as i32, icon, accent);
    let brush = CreateSolidBrush(BG);
    let info = MENUINFO {
        cbSize: mem::size_of::<MENUINFO>() as u32,
        fMask: MIM_BACKGROUND | MIM_STYLE,
        dwStyle: MNS_NOCHECK,
        hbrBack: brush,
        ..Default::default()
    };
    SetMenuInfo(menu, &info);
    for row in &model.rows {
        let flags = MF_OWNERDRAW | if row.enabled { MF_ENABLED } else { MF_GRAYED };
        AppendMenuW(menu, flags, row.id, null());
    }
    CURRENT.set(Some(model));
    SetForegroundWindow(owner);
    let selected = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON,
        p.x,
        p.y,
        0,
        owner,
        null(),
    ) as usize;
    CURRENT.set(None);
    PostMessageW(owner, WM_NULL, 0, 0);
    DestroyMenu(menu);
    DeleteObject(brush);
    selected
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "render to an in-memory bitmap only"]
    fn render_tray_offscreen() {
        unsafe {
            let keys = [
                hotkeys::DEFAULTS[0],
                hotkeys::DEFAULTS[1],
                hotkeys::DEFAULTS[0],
                hotkeys::DEFAULTS[1],
            ];
            let icon = tray_icon(GetModuleHandleW(null()));
            let model = Menu::new(
                keys,
                &Status {
                    buffering: true,
                    ..Default::default()
                },
                144,
                icon,
                native_accent(crate::config::DEFAULT_ACCENT),
            );
            let width = model.px(284);
            let height: i32 = model.rows.iter().map(|r| model.height(r.id)).sum();
            let dc = CreateCompatibleDC(null_mut());
            assert!(!dc.is_null());
            let mut info = BITMAPINFO::default();
            info.bmiHeader.biSize = mem::size_of::<BITMAPINFOHEADER>() as u32;
            info.bmiHeader.biWidth = width;
            info.bmiHeader.biHeight = -height;
            info.bmiHeader.biPlanes = 1;
            info.bmiHeader.biBitCount = 32;
            let mut bits = null_mut();
            let bmp = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            assert!(!bmp.is_null() && !bits.is_null());
            let old = SelectObject(dc, bmp);
            let mut top = 0;
            for row in &model.rows {
                let bottom = top + model.height(row.id);
                model.draw(
                    row,
                    dc,
                    RECT {
                        left: 0,
                        top,
                        right: width,
                        bottom,
                    },
                    row.id == 1,
                );
                top = bottom;
            }
            GdiFlush();
            let mut pixels =
                std::slice::from_raw_parts(bits.cast::<u8>(), (width * height * 4) as usize)
                    .to_vec();
            for px in pixels.as_chunks_mut::<4>().0.iter_mut() {
                px.swap(0, 2);
                px[3] = 255;
            }
            SelectObject(dc, old);
            DeleteObject(bmp);
            DeleteDC(dc);
            if !icon.is_null() {
                DestroyIcon(icon);
            }
            assert!(pixels.iter().any(|v| *v > 180));
            image::save_buffer(
                "target/qa102/tray.png",
                &pixels,
                width as u32,
                height as u32,
                image::ColorType::Rgba8,
            )
            .unwrap();
        }
    }

    #[test]
    fn actions_match_capture_state() {
        let keys = [
            hotkeys::DEFAULTS[0],
            hotkeys::DEFAULTS[1],
            hotkeys::DEFAULTS[0],
            hotkeys::DEFAULTS[1],
        ];
        let idle = Menu::new(keys, &Status::default(), 96, null_mut(), 0xffb0c4);
        assert!(!idle.rows[1].enabled);
        assert_eq!(idle.rows[3].label, "Начать запись");
        let active = Menu::new(
            keys,
            &Status {
                recording: true,
                buffering: true,
                ..Default::default()
            },
            144,
            null_mut(),
            0x123456,
        );
        assert_eq!(active.rows[1].color, 0x123456);
        assert!(active.rows[1].enabled);
        assert_eq!(active.rows[2].label, "Выключить откаты");
        assert_eq!(active.rows[3].label, "Остановить запись");
        assert_eq!(active.rows[3].key, keys[1].label());
        assert_eq!(active.height(1), 42);
    }
}
