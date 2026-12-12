//! Owner-draw only while the native popup is open. The system keeps navigation and item strings.
#![allow(unsafe_code)]

use std::cell::RefCell;
use windows::{
    Win32::{
        Foundation::{COLORREF, ERROR_SUCCESS, LPARAM, SIZE},
        Graphics::Gdi::{
            CreateFontIndirectW, CreateSolidBrush, DT_END_ELLIPSIS, DT_SINGLELINE, DT_VCENTER,
            DeleteObject, DrawTextW, FillRect, GetDC, GetTextExtentPoint32W, HBRUSH, HFONT,
            ReleaseDC, RestoreDC, SaveDC, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
        },
        System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
        UI::{
            Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
            Controls::{
                DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODS_DISABLED, ODS_GRAYED, ODS_SELECTED, ODT_MENU,
            },
            HiDpi::{GetDpiForSystem, SystemParametersInfoForDpi},
            WindowsAndMessaging::{
                GetMenuItemCount, HMENU, MENUINFO, MENUITEMINFOW, MFT_OWNERDRAW, MIIM_DATA,
                MIIM_FTYPE, MIM_BACKGROUND, NONCLIENTMETRICSW, SPI_GETHIGHCONTRAST,
                SPI_GETNONCLIENTMETRICS, SetMenuInfo, SetMenuItemInfoW, SystemParametersInfoW,
                WM_DRAWITEM, WM_MEASUREITEM,
            },
        },
    },
    core::w,
};

use super::MenuEntry;

const BACKGROUND: COLORREF = COLORREF(0x202020);
const HOVER: COLORREF = COLORREF(0x414141);
const MUTED: COLORREF = COLORREF(0xadadad);
const TEXT: COLORREF = COLORREF(0xfafafa);

fn should_draw(light: Option<u32>, contrast: Option<bool>) -> bool {
    light == Some(0) && contrast == Some(false)
}

fn enabled() -> bool {
    let mut light = 1u32;
    let mut len = size_of::<u32>() as u32;
    let mut contrast = HIGHCONTRASTW {
        cbSize: size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    // SAFETY: both calls write into live, correctly sized structures.
    unsafe {
        let read = RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut light).cast()),
            Some(&raw mut len),
        );
        let high = SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            contrast.cbSize,
            Some((&raw mut contrast).cast()),
            Default::default(),
        );
        should_draw(
            (read == ERROR_SUCCESS).then_some(light),
            high.ok()
                .map(|()| contrast.dwFlags.contains(HCF_HIGHCONTRASTON)),
        )
    }
}

struct Palette {
    font: HFONT,
    background: HBRUSH,
    hover: HBRUSH,
    padding: i32,
    labels: Vec<Vec<u16>>,
}

impl Drop for Palette {
    fn drop(&mut self) {
        // SAFETY: these are our objects. The popup was destroyed and DC selections restored.
        unsafe {
            let _ = DeleteObject(self.font.into());
            let _ = DeleteObject(self.background.into());
            let _ = DeleteObject(self.hover.into());
        }
    }
}

thread_local! {
    static POPUP: RefCell<Option<Palette>> = const { RefCell::new(None) };
}

pub(super) struct Scope;

impl Scope {
    pub(super) fn begin() -> Option<Self> {
        if !enabled() || POPUP.with_borrow(Option::is_some) {
            return None;
        }
        Self::create()
    }

    fn create() -> Option<Self> {
        let mut metrics = NONCLIENTMETRICSW {
            cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
            ..Default::default()
        };
        // SAFETY: the SPI structure has the declared size and the new handles are owned here.
        let palette = unsafe {
            let dpi = GetDpiForSystem();
            SystemParametersInfoForDpi(
                SPI_GETNONCLIENTMETRICS.0,
                metrics.cbSize,
                Some((&raw mut metrics).cast()),
                0,
                dpi,
            )
            .ok()?;
            Palette {
                font: CreateFontIndirectW(&metrics.lfMenuFont),
                background: CreateSolidBrush(BACKGROUND),
                hover: CreateSolidBrush(HOVER),
                padding: (dpi / 8).max(8) as i32,
                labels: Vec::new(),
            }
        };
        if palette.font.is_invalid()
            || palette.background.is_invalid()
            || palette.hover.is_invalid()
        {
            return None;
        }
        POPUP.set(Some(palette));
        Some(Self)
    }

    pub(super) fn style(&self, menu: HMENU, entry: &MenuEntry) {
        let label = match entry {
            MenuEntry::Label(label) | MenuEntry::Item { label, .. } => label.clone(),
            MenuEntry::Submenu { label, .. } => format!("{label}    ›"),
            MenuEntry::Separator => return,
        };
        POPUP.with_borrow_mut(|popup| {
            let Some(palette) = popup else { return };
            let info = MENUINFO {
                cbSize: size_of::<MENUINFO>() as u32,
                fMask: MIM_BACKGROUND,
                hbrBack: palette.background,
                ..Default::default()
            };
            let item = MENUITEMINFOW {
                cbSize: size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_FTYPE | MIIM_DATA,
                fType: MFT_OWNERDRAW,
                dwItemData: palette.labels.len() + 1,
                ..Default::default()
            };
            // SAFETY: called immediately after appending to a live menu on the owning thread.
            unsafe {
                let count = GetMenuItemCount(Some(menu));
                if count > 0 && SetMenuItemInfoW(menu, (count - 1) as u32, true, &item).is_ok() {
                    palette.labels.push(label.encode_utf16().collect());
                    let _ = SetMenuInfo(menu, &info);
                }
            }
        });
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        POPUP.set(None);
    }
}

/// SAFETY: only called from the window procedure with Windows' synchronous item messages.
pub(super) unsafe fn handle(message: u32, param: LPARAM) -> bool {
    POPUP.with_borrow(|popup| {
        let Some(p) = popup else { return false };
        if param.0 == 0 {
            return false;
        }
        unsafe {
            match message {
                WM_MEASUREITEM => {
                    let item = &mut *(param.0 as *mut MEASUREITEMSTRUCT);
                    if item.CtlType != ODT_MENU {
                        return false;
                    }
                    let Some(label) = p.labels.get(item.itemData.wrapping_sub(1)) else {
                        return false;
                    };
                    let dc = GetDC(None);
                    if dc.is_invalid() {
                        return false;
                    }
                    let old = SelectObject(dc, p.font.into());
                    let mut size = SIZE::default();
                    let ok = GetTextExtentPoint32W(dc, label, &mut size);
                    let _ = SelectObject(dc, old);
                    let _ = ReleaseDC(None, dc);
                    item.itemWidth = (size.cx + p.padding * 3) as u32;
                    item.itemHeight = (size.cy + p.padding) as u32;
                    ok.as_bool()
                }
                WM_DRAWITEM => {
                    let item = &*(param.0 as *const DRAWITEMSTRUCT);
                    if item.CtlType != ODT_MENU {
                        return false;
                    }
                    let Some(label) = p.labels.get(item.itemData.wrapping_sub(1)) else {
                        return false;
                    };
                    let dc = item.hDC;
                    let saved = SaveDC(dc);
                    if saved == 0 {
                        return false;
                    }
                    let disabled = item.itemState.0 & (ODS_DISABLED.0 | ODS_GRAYED.0) != 0;
                    let hover = !disabled && item.itemState.0 & ODS_SELECTED.0 != 0;
                    let mut rect = item.rcItem;
                    FillRect(dc, &rect, if hover { p.hover } else { p.background });
                    rect.left += p.padding;
                    let _ = SelectObject(dc, p.font.into());
                    SetTextColor(dc, if disabled { MUTED } else { TEXT });
                    SetBkMode(dc, TRANSPARENT);
                    DrawTextW(
                        dc,
                        &mut label.clone(),
                        &mut rect,
                        DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
                    );
                    let _ = RestoreDC(dc, saved);
                    true
                }
                _ => false,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_popup_measures_and_paints_into_an_offscreen_bitmap() {
        use windows::Win32::{
            Foundation::RECT,
            Graphics::Gdi::{CreateBitmap, CreateCompatibleDC, DeleteDC, GetPixel},
            UI::WindowsAndMessaging::{
                AppendMenuW, CreatePopupMenu, DestroyMenu, GetMenuItemInfoW, MF_STRING,
            },
        };
        let theme = Scope::create().unwrap();
        // SAFETY: all handles are private to this test. No menu is displayed.
        unsafe {
            let menu = CreatePopupMenu().unwrap();
            AppendMenuW(menu, MF_STRING, 1, w!("Container")).unwrap();
            theme.style(menu, &MenuEntry::Label("Container".into()));
            let mut item = MENUITEMINFOW {
                cbSize: size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_DATA | MIIM_FTYPE,
                ..Default::default()
            };
            GetMenuItemInfoW(menu, 0, true, &mut item).unwrap();
            assert!(item.fType.contains(MFT_OWNERDRAW));
            let mut measure = MEASUREITEMSTRUCT {
                CtlType: ODT_MENU,
                itemData: item.dwItemData,
                ..Default::default()
            };
            assert!(handle(WM_MEASUREITEM, LPARAM((&raw mut measure) as isize)));
            assert!(measure.itemWidth > 0 && measure.itemHeight > 0);
            let dc = CreateCompatibleDC(None);
            let bitmap = CreateBitmap(220, 40, 1, 32, None);
            let old = SelectObject(dc, bitmap.into());
            for (state, expected) in [(ODS_SELECTED, HOVER), (ODS_DISABLED, BACKGROUND)] {
                let draw = DRAWITEMSTRUCT {
                    CtlType: ODT_MENU,
                    itemData: item.dwItemData,
                    itemState: state,
                    hDC: dc,
                    rcItem: RECT {
                        right: 220,
                        bottom: 40,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                assert!(handle(WM_DRAWITEM, LPARAM((&raw const draw) as isize)));
                assert_eq!(GetPixel(dc, 1, 1), expected);
            }
            let _ = SelectObject(dc, old);
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(dc);
            DestroyMenu(menu).unwrap();
        }
        drop(theme);
        assert!(POPUP.with_borrow(Option::is_none));
    }

    #[test]
    fn native_when_light_high_contrast_or_unknown() {
        assert!(should_draw(Some(0), Some(false)));
        assert!(!should_draw(Some(0), Some(true)));
        assert!(!should_draw(Some(1), Some(false)));
        assert!(!should_draw(None, Some(false)));
        assert!(!should_draw(Some(0), None));
    }
}
