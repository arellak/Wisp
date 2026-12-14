//! The notification-area icon of wispd (ADR-003): icon, tooltip, context menu and balloon
//! notifications, which Windows 10 and 11 show as toasts. The caller describes the tray with
//! plain data; this module only draws it.

#[cfg(windows)]
mod dark;
#[cfg(any(windows, test))]
mod queue;
#[cfg(windows)]
mod win32;

use std::io;

pub type CommandId = u16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuEntry {
    Label(String),
    Separator,
    Submenu {
        label: String,
        entries: Vec<MenuEntry>,
    },
    Item {
        target: Option<String>,
        id: CommandId,
        label: String,
        enabled: bool,
        default: bool,
    },
}

/// A square RGBA image, rows top to bottom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IconImage {
    pub size: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayModel {
    pub icon: IconImage,
    pub tooltip: String,
    pub menu: Vec<MenuEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayEvent {
    Command(CommandId),
    Target(CommandId, String),
    /// A click on the icon, or Enter while it has the keyboard focus.
    Activate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub level: NoticeLevel,
    pub title: String,
    pub body: String,
}

#[derive(Debug, thiserror::Error)]
pub enum TrayError {
    #[error("the tray icon is not supported on this platform")]
    Unsupported,
    #[error("cannot create the tray icon: {0}")]
    Create(#[from] io::Error),
}

pub type EventSink = Box<dyn Fn(TrayEvent) + Send + 'static>;

/// The running tray icon. It lives on its own thread with a Win32 message loop and is removed
/// when this handle is dropped.
pub struct Tray {
    #[cfg(windows)]
    shell: win32::Shell,
}

impl Tray {
    pub fn spawn(events: EventSink) -> Result<Self, TrayError> {
        #[cfg(windows)]
        {
            Ok(Self {
                shell: win32::Shell::spawn(events)?,
            })
        }
        #[cfg(not(windows))]
        {
            drop(events);
            Err(TrayError::Unsupported)
        }
    }

    /// The edge length in pixels the notification area draws icons at.
    pub fn icon_size(&self) -> u32 {
        #[cfg(windows)]
        {
            self.shell.icon_size()
        }
        #[cfg(not(windows))]
        {
            16
        }
    }

    /// Shows the icon on the first call, then replaces icon, tooltip and menu.
    pub fn update(&self, model: TrayModel) {
        #[cfg(windows)]
        self.shell.update(model);
        #[cfg(not(windows))]
        drop(model);
    }

    pub fn notify(&self, notice: Notice) {
        #[cfg(windows)]
        self.shell.notify(notice);
        #[cfg(not(windows))]
        drop(notice);
    }
}

/// Asks an OK/Cancel question in a message box and blocks until it is answered.
pub fn confirm(title: &str, text: &str) -> bool {
    #[cfg(windows)]
    {
        win32::confirm(title, text)
    }
    #[cfg(not(windows))]
    {
        let _ = (title, text);
        true
    }
}

/// An icon in the layout `CreateIconFromResourceEx` reads: a 32-bit bottom-up DIB with alpha,
/// followed by an all-zero AND mask.
pub(crate) fn icon_resource(image: &IconImage) -> Vec<u8> {
    let size = image.size as usize;
    let mask_stride = size.div_ceil(32) * 4;
    let pixels = size * size * 4;
    let mask = mask_stride * size;
    let mut out = Vec::with_capacity(40 + pixels + mask);
    let header: [u32; 10] = [
        40,
        image.size,
        image.size * 2,
        1 | (32 << 16),
        0,
        (pixels + mask) as u32,
        0,
        0,
        0,
        0,
    ];
    for field in header {
        out.extend_from_slice(&field.to_le_bytes());
    }
    for row in image.rgba.chunks_exact(size * 4).rev() {
        for [r, g, b, a] in row.as_chunks::<4>().0 {
            out.extend_from_slice(&[*b, *g, *r, *a]);
        }
    }
    out.resize(out.len() + mask, 0);
    out
}

const ELLIPSIS: u16 = 0x2026;

/// Copies `text` into a fixed, NUL-terminated UTF-16 buffer, cutting it with an ellipsis when it
/// does not fit.
pub(crate) fn fill_wide<const N: usize>(text: &str, buffer: &mut [u16; N]) {
    let wide: Vec<u16> = text.encode_utf16().collect();
    let room = N - 1;
    let used = if wide.len() <= room {
        buffer[..wide.len()].copy_from_slice(&wide);
        wide.len()
    } else {
        let mut cut = room - 1;
        if (0xD800..0xDC00).contains(&wide[cut - 1]) {
            cut -= 1;
        }
        buffer[..cut].copy_from_slice(&wide[..cut]);
        buffer[cut] = ELLIPSIS;
        cut + 1
    };
    buffer[used..].fill(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_resource_is_a_bottom_up_bgra_dib_with_a_mask() {
        let mut rgba = vec![0u8; 2 * 2 * 4];
        rgba[..4].copy_from_slice(&[10, 20, 30, 255]);
        let bytes = icon_resource(&IconImage { size: 2, rgba });
        assert_eq!(bytes.len(), 40 + 16 + 8);
        assert_eq!(&bytes[..4], &40u32.to_le_bytes());
        assert_eq!(
            &bytes[8..12],
            &4u32.to_le_bytes(),
            "height counts color and mask",
        );
        assert_eq!(&bytes[12..14], &1u16.to_le_bytes());
        assert_eq!(&bytes[14..16], &32u16.to_le_bytes());
        assert_eq!(
            &bytes[40 + 8..40 + 12],
            &[30, 20, 10, 255],
            "the top-left pixel is stored in the last row, as BGRA",
        );
        assert!(bytes[56..].iter().all(|b| *b == 0));
    }

    #[test]
    fn wide_text_is_terminated_and_cut_with_an_ellipsis() {
        let mut buffer = [0xFFFFu16; 8];
        fill_wide("Wisp", &mut buffer);
        assert_eq!(String::from_utf16_lossy(&buffer[..4]), "Wisp");
        assert!(buffer[4..].iter().all(|c| *c == 0));

        fill_wide("engine running", &mut buffer);
        let end = buffer.iter().position(|c| *c == 0).unwrap();
        assert_eq!(end, 7);
        assert_eq!(String::from_utf16_lossy(&buffer[..end]), "engine…");
    }
}
