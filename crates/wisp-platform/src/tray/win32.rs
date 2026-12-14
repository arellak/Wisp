#![allow(unsafe_code)]

use std::{
    cell::RefCell,
    io,
    sync::mpsc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use tracing::{debug, warn};
use windows::{
    Win32::{
        Foundation::{ERROR_CLASS_ALREADY_EXISTS, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::{
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForSystem,
                GetSystemMetricsForDpi, SetThreadDpiAwarenessContext,
            },
            Input::KeyboardAndMouse::GetDoubleClickTime,
            Shell::{
                NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_ERROR, NIIF_INFO,
                NIIF_RESPECT_QUIET_TIME, NIIF_WARNING, NIM_ADD, NIM_DELETE, NIM_MODIFY,
                NIM_SETVERSION, NIN_BALLOONHIDE, NIN_BALLOONSHOW, NIN_BALLOONTIMEOUT,
                NIN_BALLOONUSERCLICK, NIN_SELECT, NINF_KEY, NOTIFYICON_VERSION_4, NOTIFYICONDATAW,
                Shell_NotifyIconW,
            },
            WindowsAndMessaging::{
                AppendMenuW, CreateIconFromResourceEx, CreatePopupMenu, CreateWindowExW,
                DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW,
                GetMessageW, HICON, HMENU, IDOK, KillTimer, LR_DEFAULTCOLOR, MB_ICONQUESTION,
                MB_OKCANCEL, MB_SETFOREGROUND, MB_TOPMOST, MF_GRAYED, MF_POPUP, MF_SEPARATOR,
                MF_STRING, MSG, MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassW,
                RegisterWindowMessageW, SM_CXSMICON, SetForegroundWindow, SetMenuDefaultItem,
                SetTimer, TPM_BOTTOMALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
                TrackPopupMenuEx, TranslateMessage, WM_APP, WM_CONTEXTMENU, WM_DESTROY,
                WM_DRAWITEM, WM_LBUTTONDBLCLK, WM_MEASUREITEM, WM_NULL, WM_TIMER, WNDCLASSW,
                WS_EX_TOOLWINDOW, WS_OVERLAPPED,
            },
        },
    },
    core::{HSTRING, PCWSTR, w},
};

use super::{
    EventSink, IconImage, MenuEntry, Notice, NoticeLevel, TrayEvent, TrayModel, fill_wide,
    icon_resource, queue::NoticeQueue,
};

const WM_TRAY: u32 = WM_APP + 1;
const WM_WAKE: u32 = WM_APP + 2;
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;
const ICON_ID: u32 = 1;
const RETRY_TIMER: usize = 1;
const NOTICE_TIMER: usize = 2;
/// How long a submitted notice holds the queue when Windows reports neither its end nor a click,
/// as with notifications turned off.
const NOTICE_AT_MOST_MS: u32 = 10_000;
const CLASS_NAME: PCWSTR = w!("WispTray");

enum Message {
    Update(TrayModel),
    Notify(Notice),
    Close,
}

#[derive(Clone, Copy)]
struct WindowHandle(HWND);

// SAFETY: a window handle is an opaque id. It is only used for PostMessageW, which may be called
// from any thread and fails harmlessly once the window is gone.
unsafe impl Send for WindowHandle {}

type Started = io::Result<(WindowHandle, u32)>;

pub(super) struct Shell {
    window: WindowHandle,
    sender: mpsc::Sender<Message>,
    icon_size: u32,
    thread: Option<JoinHandle<()>>,
}

impl Shell {
    pub(super) fn spawn(events: EventSink) -> io::Result<Self> {
        let (sender, receiver) = mpsc::channel();
        let (ready, started) = mpsc::sync_channel::<Started>(1);
        let thread = thread::Builder::new()
            .name("wispd-tray".to_owned())
            .spawn(move || run(receiver, events, ready))?;
        let outcome = started.recv();
        match outcome {
            Ok(Ok((window, icon_size))) => Ok(Self {
                window,
                sender,
                icon_size,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err(io::Error::other("the tray thread ended while starting"))
            }
        }
    }

    pub(super) fn icon_size(&self) -> u32 {
        self.icon_size
    }

    pub(super) fn update(&self, model: TrayModel) {
        self.post(Message::Update(model));
    }

    pub(super) fn notify(&self, notice: Notice) {
        self.post(Message::Notify(notice));
    }

    fn post(&self, message: Message) {
        if self.sender.send(message).is_err() {
            return;
        }
        // SAFETY: see `WindowHandle`.
        if let Err(e) = unsafe { PostMessageW(Some(self.window.0), WM_WAKE, WPARAM(0), LPARAM(0)) }
        {
            debug!(error = %e, "cannot wake the tray thread");
        }
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        self.post(Message::Close);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(super) fn confirm(title: &str, text: &str) -> bool {
    // SAFETY: MessageBoxW only reads the two strings, which outlive the call.
    let answer = unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(text),
            &HSTRING::from(title),
            MB_OKCANCEL | MB_ICONQUESTION | MB_SETFOREGROUND | MB_TOPMOST,
        )
    };
    answer == IDOK
}

struct OwnedIcon(HICON);

impl OwnedIcon {
    fn new(image: &IconImage) -> windows::core::Result<Self> {
        let size = i32::try_from(image.size).unwrap_or(16);
        // SAFETY: the buffer is a complete icon resource (see `icon_resource`) and outlives the call.
        unsafe {
            CreateIconFromResourceEx(
                &icon_resource(image),
                true,
                0x0003_0000,
                size,
                size,
                LR_DEFAULTCOLOR,
            )
        }
        .map(Self)
    }
}

impl Drop for OwnedIcon {
    fn drop(&mut self) {
        // SAFETY: the icon was created by CreateIconFromResourceEx and is destroyed exactly once.
        let _ = unsafe { DestroyIcon(self.0) };
    }
}

// Explorer can still reject NIM_ADD after TaskbarCreated at login. No polling
// once the icon is present, and no dependence on an engine state change.
#[derive(Default)]
struct AddRetry {
    attempts: usize,
    pending: bool,
}

impl AddRetry {
    fn schedule(&mut self, window: HWND) {
        const DELAYS_MS: [u32; 6] = [500, 1000, 2000, 4000, 8000, 16000];
        if !self.pending
            && let Some(&delay) = DELAYS_MS.get(self.attempts)
        {
            self.attempts += 1;
            // SAFETY: this timer belongs to the tray thread's window and uses no callback.
            self.pending = unsafe { SetTimer(Some(window), RETRY_TIMER, delay, None) != 0 };
            if !self.pending {
                warn!("cannot schedule tray icon retry");
            }
        }
    }

    fn cancel(&mut self, window: HWND) -> bool {
        if !std::mem::take(&mut self.pending) {
            return false;
        }
        // SAFETY: this timer belongs to the tray window on the current thread.
        let _ = unsafe { KillTimer(Some(window), RETRY_TIMER) };
        true
    }

    fn reset(&mut self, window: HWND) {
        self.cancel(window);
        self.attempts = 0;
    }
}

struct State {
    window: HWND,
    receiver: mpsc::Receiver<Message>,
    events: EventSink,
    model: Option<TrayModel>,
    icon: Option<OwnedIcon>,
    shown: bool,
    retry: AddRetry,
    taskbar_created: u32,
    last_activate: Option<Instant>,
    notices: NoticeQueue,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Runs `f` on the tray state of this thread. Returns `None` before the state exists and when
/// the state is already borrowed further up the stack (a window message sent from inside `f`).
fn with_state<T>(f: impl FnOnce(&mut State) -> T) -> Option<T> {
    STATE.with(|cell| cell.try_borrow_mut().ok()?.as_mut().map(f))
}

impl State {
    fn data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.window,
            uID: ICON_ID,
            ..Default::default()
        }
    }

    fn apply(&mut self, model: TrayModel) {
        let previous = if self.model.as_ref().map(|m| &m.icon) == Some(&model.icon) {
            None
        } else {
            match OwnedIcon::new(&model.icon) {
                Ok(icon) => self.icon.replace(icon),
                Err(e) => {
                    warn!(error = %e, "cannot create the tray icon image");
                    None
                }
            }
        };
        self.model = Some(model);
        self.show();
        drop(previous);
    }

    fn show(&mut self) {
        let Some(model) = &self.model else {
            return;
        };
        let mut data = self.data();
        data.uFlags = NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
        data.uCallbackMessage = WM_TRAY;
        if let Some(icon) = &self.icon {
            data.uFlags |= NIF_ICON;
            data.hIcon = icon.0;
        }
        fill_wide(&model.tooltip, &mut data.szTip);
        // SAFETY: `data` is a fully initialised NOTIFYICONDATAW for this thread's window.
        unsafe {
            if self.shown {
                if !Shell_NotifyIconW(NIM_MODIFY, &data).as_bool() {
                    debug!("cannot update the tray icon");
                }
            } else if Shell_NotifyIconW(NIM_ADD, &data).as_bool() {
                data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                let _ = Shell_NotifyIconW(NIM_SETVERSION, &data);
                self.shown = true;
                self.retry.reset(self.window);
            } else {
                self.retry.schedule(self.window);
                debug!(
                    retry_pending = self.retry.pending,
                    "cannot add the tray icon",
                );
            }
        }
    }

    fn enqueue(&mut self, notice: Notice) {
        if let Some(notice) = self.notices.offer(notice) {
            self.submit(notice);
        }
    }

    fn notice_ended(&mut self) {
        // SAFETY: this timer belongs to the tray window on the current thread.
        let _ = unsafe { KillTimer(Some(self.window), NOTICE_TIMER) };
        if let Some(next) = self.notices.finished() {
            self.submit(next);
        }
    }

    fn submit(&mut self, mut notice: Notice) {
        loop {
            if self.balloon(&notice) {
                // SAFETY: this timer belongs to the tray thread's window and uses no callback.
                if unsafe { SetTimer(Some(self.window), NOTICE_TIMER, NOTICE_AT_MOST_MS, None) }
                    == 0
                {
                    debug!("cannot schedule the next tray notification");
                }
                return;
            }
            match self.notices.finished() {
                Some(next) => notice = next,
                None => return,
            }
        }
    }

    fn balloon(&self, notice: &Notice) -> bool {
        if !self.shown {
            debug!(title = %notice.title, "no tray icon to show a notification at");
            return false;
        }
        let mut data = self.data();
        data.uFlags = NIF_INFO;
        fill_wide(&notice.title, &mut data.szInfoTitle);
        fill_wide(&notice.body, &mut data.szInfo);
        data.dwInfoFlags = NIIF_RESPECT_QUIET_TIME
            | match notice.level {
                NoticeLevel::Info => NIIF_INFO,
                NoticeLevel::Warning => NIIF_WARNING,
                NoticeLevel::Error => NIIF_ERROR,
            };
        // SAFETY: as in `show`.
        let submitted = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) }.as_bool();
        if submitted {
            debug!(title = %notice.title, "tray notification submitted");
        } else {
            debug!(title = %notice.title, "cannot show a tray notification");
        }
        submitted
    }

    fn remove(&mut self) {
        self.retry.reset(self.window);
        if self.shown {
            // SAFETY: as in `show`.
            let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &self.data()) };
            self.shown = false;
        }
    }

    /// One activation per double-click: the shell reports both clicks.
    fn take_activation(&mut self) -> bool {
        // SAFETY: no preconditions.
        let window = Duration::from_millis(u64::from(unsafe { GetDoubleClickTime() }));
        let now = Instant::now();
        let fresh = self
            .last_activate
            .is_none_or(|last| now.duration_since(last) > window);
        if fresh {
            self.last_activate = Some(now);
        }
        fresh
    }
}

fn run(receiver: mpsc::Receiver<Message>, events: EventSink, ready: mpsc::SyncSender<Started>) {
    // SAFETY: plain Win32 calls that create a window owned by this thread.
    let created = unsafe { create_window() };
    let window = match created {
        Ok(window) => window,
        Err(e) => {
            let _ = ready.send(Err(e.into()));
            return;
        }
    };
    // SAFETY: no preconditions; the string is a static literal.
    let (icon_size, taskbar_created) = unsafe {
        let size = GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForSystem());
        (
            u32::try_from(size).unwrap_or(16).max(16),
            RegisterWindowMessageW(w!("TaskbarCreated")),
        )
    };
    STATE.with_borrow_mut(|state| {
        *state = Some(State {
            window,
            receiver,
            events,
            model: None,
            icon: None,
            shown: false,
            retry: AddRetry::default(),
            taskbar_created,
            last_activate: None,
            notices: NoticeQueue::default(),
        });
    });
    if ready.send(Ok((WindowHandle(window), icon_size))).is_err() {
        // SAFETY: the window belongs to this thread.
        let _ = unsafe { DestroyWindow(window) };
    }
    let mut message = MSG::default();
    // SAFETY: the standard message loop of this thread; GetMessageW returns -1 on error, 0 on
    // WM_QUIT.
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    STATE.with_borrow_mut(|state| *state = None);
}

unsafe fn create_window() -> windows::core::Result<HWND> {
    unsafe {
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = HINSTANCE::from(GetModuleHandleW(None)?);
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: CLASS_NAME,
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            let error = windows::core::Error::from_thread();
            if error.code() != ERROR_CLASS_ALREADY_EXISTS.to_hresult() {
                return Err(error);
            }
        }
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            CLASS_NAME,
            w!("Wisp"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
    }
}

fn emit(event: TrayEvent) {
    with_state(|state| (state.events)(event));
}

fn drain(window: HWND) {
    loop {
        match with_state(|state| state.receiver.try_recv().ok()).flatten() {
            Some(Message::Update(model)) => {
                with_state(|state| state.apply(model));
            }
            Some(Message::Notify(notice)) => {
                with_state(|state| state.enqueue(notice));
            }
            Some(Message::Close) => {
                // SAFETY: the window belongs to this thread; WM_DESTROY removes the icon.
                let _ = unsafe { DestroyWindow(window) };
                return;
            }
            None => return,
        }
    }
}

fn low_word(value: usize) -> u32 {
    (value & 0xFFFF) as u32
}

fn signed_low(value: usize) -> i32 {
    i32::from((value & 0xFFFF) as u16 as i16)
}

fn signed_high(value: usize) -> i32 {
    i32::from(((value >> 16) & 0xFFFF) as u16 as i16)
}

fn on_tray(window: HWND, wparam: WPARAM, lparam: LPARAM) {
    match low_word(lparam.0 as usize) {
        NIN_BALLOONSHOW => debug!("Windows reported a tray notification displayed"),
        NIN_BALLOONUSERCLICK | NIN_BALLOONHIDE | NIN_BALLOONTIMEOUT => {
            debug!(
                event = low_word(lparam.0 as usize),
                "Windows reported a tray notification ended",
            );
            with_state(State::notice_ended);
        }
        WM_CONTEXTMENU => show_menu(window, signed_low(wparam.0), signed_high(wparam.0)),
        NIN_SELECT | NIN_KEYSELECT | WM_LBUTTONDBLCLK
            if with_state(State::take_activation).unwrap_or(false) =>
        {
            debug!(event = low_word(lparam.0 as usize), "tray icon activated");
            emit(TrayEvent::Activate);
        }
        _ => {}
    }
}

fn show_menu(window: HWND, x: i32, y: i32) {
    let Some(entries) = with_state(|state| state.model.as_ref().map(|m| m.menu.clone())).flatten()
    else {
        return;
    };
    // Updates may arrive in the popup's message loop. Resolve the selection against the
    // snapshot the user saw, even when the items have since moved.
    let mut actions = Vec::new();
    // SAFETY: the menu and all attached submenus live and die on the window thread.
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let theme = super::dark::Scope::begin();
        for entry in &entries {
            if let Err(e) = append(menu, entry, &mut actions, theme.as_ref()) {
                debug!(error = %e, "cannot add a tray menu entry");
            }
        }
        let _ = SetForegroundWindow(window);
        let selected = TrackPopupMenuEx(
            menu,
            (TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_RETURNCMD | TPM_NONOTIFY).0,
            x,
            y,
            window,
            None,
        );
        let _ = PostMessageW(Some(window), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        if selected.0 > 0
            && let Some(event) = actions.get(selected.0 as usize - 1)
        {
            emit(event.clone());
        }
    }
}

unsafe fn append(
    menu: HMENU,
    entry: &MenuEntry,
    actions: &mut Vec<TrayEvent>,
    theme: Option<&super::dark::Scope>,
) -> windows::core::Result<()> {
    unsafe {
        match entry {
            MenuEntry::Label(text) => AppendMenuW(
                menu,
                MF_STRING | MF_GRAYED,
                0,
                &HSTRING::from(text.as_str()),
            ),
            MenuEntry::Separator => AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()),
            MenuEntry::Submenu { label, entries } => {
                let child = CreatePopupMenu()?;
                let attached = entries
                    .iter()
                    .try_for_each(|entry| append(child, entry, actions, theme))
                    .and_then(|()| {
                        AppendMenuW(
                            menu,
                            MF_POPUP,
                            child.0 as usize,
                            &HSTRING::from(label.as_str()),
                        )
                    });
                if attached.is_err() {
                    let _ = DestroyMenu(child);
                }
                attached
            }
            MenuEntry::Item {
                target,
                id,
                label,
                enabled,
                default,
            } => {
                let flags = if *enabled {
                    MF_STRING
                } else {
                    MF_STRING | MF_GRAYED
                };
                actions.push(match target {
                    Some(value) => TrayEvent::Target(*id, value.clone()),
                    None => TrayEvent::Command(*id),
                });
                AppendMenuW(menu, flags, actions.len(), &HSTRING::from(label.as_str()))?;
                if *default {
                    SetMenuDefaultItem(menu, actions.len() as u32, 0)?;
                }
                Ok(())
            }
        }?;
        if let Some(theme) = theme {
            theme.style(menu, entry);
        }
        Ok(())
    }
}

extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        // SAFETY: Windows supplies a live DRAWITEMSTRUCT or MEASUREITEMSTRUCT for this call.
        WM_DRAWITEM | WM_MEASUREITEM if unsafe { super::dark::handle(message, lparam) } => {
            return LRESULT(1);
        }
        WM_WAKE => drain(window),
        WM_TIMER if wparam.0 == RETRY_TIMER => {
            with_state(|state| {
                if state.retry.cancel(window) && !state.shown {
                    state.show();
                }
            });
        }
        WM_TIMER if wparam.0 == NOTICE_TIMER => {
            debug!("no end reported for the tray notification, showing the next");
            with_state(State::notice_ended);
        }
        WM_TRAY => on_tray(window, wparam, lparam),
        WM_DESTROY => {
            with_state(State::remove);
            // SAFETY: ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
        }
        _ if with_state(|state| state.taskbar_created == message).unwrap_or(false) => {
            with_state(|state| {
                state.retry.reset(window);
                state.shown = false;
                state.show();
            });
        }
        // SAFETY: default handling for every other message of this window.
        _ => return unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
    LRESULT(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_retries_stop_and_reset_without_a_model_change() {
        // Use a private, invisible window on its own message thread.
        thread::spawn(|| {
            // SAFETY: this thread owns the window until it destroys it below.
            let window = unsafe { create_window() }.unwrap();
            let mut retry = AddRetry::default();
            for attempt in 1..=6 {
                retry.schedule(window);
                retry.schedule(window);
                assert_eq!(retry.attempts, attempt, "one timer per retry");
                assert!(retry.cancel(window));
            }
            retry.schedule(window);
            assert!(!retry.pending);
            retry.reset(window);
            retry.schedule(window);
            assert_eq!(retry.attempts, 1);
            assert!(retry.pending);
            retry.reset(window);
            assert!(!retry.cancel(window), "ignore a stale timer after success");
            // SAFETY: the window was created above on this thread.
            unsafe { DestroyWindow(window) }.unwrap();
        })
        .join()
        .unwrap();
    }

    #[test]
    fn notices_without_a_tray_icon_do_not_hold_the_queue() {
        let mut state = State {
            window: HWND::default(),
            receiver: mpsc::channel().1,
            events: Box::new(|_| {}),
            model: None,
            icon: None,
            shown: false,
            retry: AddRetry::default(),
            taskbar_created: 0,
            last_activate: None,
            notices: NoticeQueue::default(),
        };
        let notice = |title: &str| Notice {
            level: NoticeLevel::Info,
            title: title.to_owned(),
            body: String::new(),
        };
        state.enqueue(notice("first"));
        state.enqueue(notice("second"));
        assert_eq!(
            state.notices.offer(notice("third")),
            Some(notice("third")),
            "GH-293: a notice that cannot be shown frees the queue at once",
        );
    }

    #[test]
    fn shell_notification_callbacks_do_not_activate_the_tray_icon() {
        let (sender, events) = mpsc::channel();
        STATE.with_borrow_mut(|state| {
            *state = Some(State {
                window: HWND::default(),
                receiver: mpsc::channel().1,
                events: Box::new(move |event| sender.send(event).unwrap()),
                model: None,
                icon: None,
                shown: true,
                retry: AddRetry::default(),
                taskbar_created: 0,
                last_activate: None,
                notices: NoticeQueue::default(),
            });
        });
        let callback = |code: u32| {
            let packed = (ICON_ID << 16) | code;
            on_tray(HWND::default(), WPARAM(0), LPARAM(packed as isize));
        };
        callback(NIN_BALLOONSHOW);
        callback(NIN_BALLOONUSERCLICK);
        assert!(events.try_recv().is_err());
        callback(NIN_SELECT);
        callback(WM_LBUTTONDBLCLK);
        assert_eq!(events.try_recv().unwrap(), TrayEvent::Activate);
        assert!(events.try_recv().is_err());
        STATE.with_borrow_mut(|state| *state = None);
    }
}
