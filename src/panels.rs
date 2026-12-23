//! Owned, modeless windows. Only the result list consumes Space.
use super::*;
use crate::bookmarks::{self, Bookmark};
pub(super) const CLASS_NAME: &str = "Hyperfinder.Tools";
const SS_NOPREFIX: u32 = 0x80;
const SS_ENDELLIPSIS: u32 = 0x4000;
const LIST: i32 = 301;
const LABEL: i32 = 302;
const NAME: i32 = 303;
const OPEN: i32 = 304;
const RENAME: i32 = 305;
const DELETE: i32 = 306;
const CLOSE: i32 = 307;
const BODY: i32 = 308;
const DETAILS: i32 = 309;
const PHOTO: i32 = 310;
const FOLDER: i32 = 311;
const PATH_ELLIPSIS: u32 = 0x8000;
const HELP: &str = concat!(
    "검색어 사이에 공백을 넣으면 순서에 관계없이 모두 찾습니다.\r\n\r\n",
    "보고서 2026     두 단어 포함\r\n",
    "ㅂㄱㅅ 2026     한글 초성과 다른 단어 조합\r\n",
    "\"월간 보고서\"     공백까지 같은 문구 찾기\r\n",
    "보고서 -임시     임시가 들어간 항목 제외\r\n",
    "*.pdf     와일드카드로 검색 (* 여러 글자, ? 한 글자)\r\n\r\n",
    "ext:xlsx,xls,csv     확장자 여러 개\r\n",
    "type:doc     문서 (image, video, audio, archive도 가능)\r\n",
    "size:>100MB     파일 크기 비교 (>, >=, <, <=)\r\n",
    "size:1MB..10MB     양 끝을 포함한 크기 범위\r\n",
    "dm:today   dm:7d     오늘 또는 최근 7일 수정\r\n",
    "dm:2026-12-01..2026-12-19     수정일 범위\r\n",
    "in:\"C:\\업무 자료\"     폴더 및 하위 폴더로 제한\r\n\r\n",
    "예시   ㅂㄱㅅ ext:pdf dm:7d -임시\r\n",
    "정규식을 켜면 검색어 전체를 정규식으로 해석합니다.\r\n\r\n",
    "Ctrl+D   즐겨찾기 저장       Ctrl+B   즐겨찾기 관리\r\n",
    "결과에서 Space   미리보기       Ctrl+Enter   탐색기에서 보기\r\n",
    "Ctrl+Shift+C   경로 복사       Esc   창 닫기"
);

#[derive(PartialEq, Eq, Copy, Clone, Default)]
enum Kind {
    #[default]
    Bookmarks,
    Preview,
    Help,
}
#[derive(Default)]
pub(super) struct Panel {
    pub hwnd: HWND,
    kind: Kind,
    entries: Vec<Bookmark>,
    path: String,
    details: String,
    folder: String,
    font: HFONT,
    dpi: u32,
    line_height: i32,
    cancel: Arc<AtomicBool>,
    image: Option<preview::Image>,
}
impl Panel {
    pub(super) unsafe fn close(&self) {
        if !self.hwnd.is_null() {
            DestroyWindow(self.hwnd);
        }
    }
    pub(super) unsafe fn refresh_bookmarks(&mut self) {
        if self.hwnd.is_null() || self.kind != Kind::Bookmarks {
            return;
        }
        if let Ok(entries) = bookmarks::load()
            && entries != self.entries
        {
            let prev = self.selected().unwrap_or_default();
            self.entries = entries;
            self.populate(prev);
        }
    }
    unsafe fn selected(&self) -> Option<usize> {
        usize::try_from(SendDlgItemMessageW(self.hwnd, LIST, LB_GETCURSEL, 0, 0))
            .ok()
            .filter(|&i| i < self.entries.len())
    }
    unsafe fn reflect(&self) {
        let e = self.selected().map(|i| &self.entries[i]);
        SetDlgItemTextW(self.hwnd, NAME, wide(e.map_or("", |e| &e.title)).as_ptr());
        let desc = e.map_or_else(
            || "검색창에서 Ctrl+D를 눌러 현재 조건을 저장하세요.".into(),
            |e| {
                let field = COLUMNS[search_chrome::sort_column(e.options.sort)];
                let direction = if e.options.descending {
                    "내림차순"
                } else {
                    "오름차순"
                };
                let kind = match e.options.kind {
                    EntryKind::All => "파일과 폴더",
                    EntryKind::Files => "파일",
                    EntryKind::Folders => "폴더",
                };
                format!(
                    "{}  ·  {kind}  ·  {field} {direction}",
                    if e.query.is_empty() {
                        "전체 목록"
                    } else {
                        &e.query
                    }
                )
            },
        );
        SetDlgItemTextW(self.hwnd, DETAILS, wide(&desc).as_ptr());
        for id in [NAME, OPEN, RENAME, DELETE] {
            EnableWindow(GetDlgItem(self.hwnd, id), i32::from(e.is_some()));
        }
    }
    unsafe fn populate(&self, index: usize) {
        SendDlgItemMessageW(self.hwnd, LIST, LB_RESETCONTENT, 0, 0);
        for e in &self.entries {
            SendDlgItemMessageW(
                self.hwnd,
                LIST,
                LB_ADDSTRING,
                0,
                wide(&e.title).as_ptr() as isize,
            );
        }
        SendDlgItemMessageW(
            self.hwnd,
            LIST,
            LB_SETCURSEL,
            index.min(self.entries.len().saturating_sub(1)),
            0,
        );
        self.reflect();
    }
    pub(super) unsafe fn set_font(&mut self, points: f32, dpi: u32) {
        let dpi = dpi.max(96);
        let font = App::create_font(-(points * dpi as f32 / 72.).round() as i32);
        if font.is_null() {
            return;
        }
        let dc = GetDC(self.hwnd);
        let prev = SelectObject(dc, font);
        let mut metrics = TEXTMETRICW::default();
        GetTextMetricsW(dc, &mut metrics);
        SelectObject(dc, prev);
        ReleaseDC(self.hwnd, dc);
        self.line_height = metrics.tmHeight;
        self.dpi = dpi;
        for id in LIST..=FOLDER {
            let child = GetDlgItem(self.hwnd, id);
            if !child.is_null() {
                SendMessageW(child, WM_SETFONT, font as usize, 1);
            }
        }
        let old = std::mem::replace(&mut self.font, font);
        if !old.is_null() {
            DeleteObject(old);
        }
        self.arrange();
    }
    unsafe fn arrange(&self) {
        let hwnd = self.hwnd;
        let mut r = RECT::default();
        GetClientRect(hwnd, &mut r);
        let d = self.dpi.max(96) as i32;
        let px = |x: i32| x * d / 96;
        let pad = px(16);
        let width = r.right - 2 * pad;
        let row = px(36).max(self.line_height + px(10));
        let bottom = r.bottom - pad - row;
        let place = |id, x, y, w, h| {
            MoveWindow(GetDlgItem(hwnd, id), x, y, w, h, 1);
        };
        place(CLOSE, r.right - pad - px(84), bottom, px(84), row);
        place(LABEL, pad, pad, width, row);
        let top = pad + row + px(4);
        match self.kind {
            Kind::Bookmarks => {
                let edit = bottom - row - px(14);
                let detail = edit - row - px(8);
                place(LIST, pad, top, width, (detail - top - px(10)).max(px(30)));
                place(DETAILS, pad, detail, width, row);
                place(NAME, pad, edit, width, row);
                place(OPEN, pad, bottom, px(84), row);
                place(RENAME, pad + px(92), bottom, px(128), row);
                place(DELETE, pad + px(228), bottom, px(84), row);
            }
            Kind::Help => place(BODY, pad, top, width, bottom - top - px(14)),
            Kind::Preview => {
                let line = self.line_height.max(px(18));
                place(DETAILS, pad, top, width, line);
                place(FOLDER, pad, top + line + px(3), width, line);
                let body_top = top + 2 * line + px(16);
                for id in [BODY, PHOTO] {
                    place(
                        id,
                        pad,
                        body_top,
                        width,
                        (bottom - body_top - px(14)).max(px(20)),
                    );
                }
                place(OPEN, pad, bottom, px(226), row);
            }
        }
        if self.kind != Kind::Bookmarks {
            let edit = GetDlgItem(hwnd, BODY);
            let mut inner = RECT::default();
            if GetClientRect(edit, &mut inner) != 0 && inner.bottom > px(40) {
                InflateRect(&mut inner, -px(12), -px(10));
                SendMessageW(edit, EM_SETRECT, 0, &inner as *const _ as isize);
            }
        }
    }
}
impl App {
    unsafe fn open_panel(&mut self, panel: Panel) {
        self.panel.close();
        self.panel = panel;
        let (title, w, h) = match self.panel.kind {
            Kind::Bookmarks => ("Hyperfinder 즐겨찾기", 560, 440),
            Kind::Help => ("Hyperfinder 검색 도움말", 620, 620),
            Kind::Preview => ("Hyperfinder 미리보기", 790, 610),
        };
        let mut r = RECT::default();
        GetWindowRect(self.hwnd, &mut r);
        let mut work = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..zeroed()
        };
        GetMonitorInfoW(
            MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST),
            &mut work,
        );
        let area = work.rcWork;
        let width = self
            .px(if self.settings.font_size >= 15. {
                w.max(720)
            } else {
                w
            })
            .min(area.right - area.left);
        let height = self.px(h).min(area.bottom - area.top);
        let x = ((r.left + r.right - width) / 2).clamp(area.left, area.right - width);
        let y = ((r.top + r.bottom - height) / 2).clamp(area.top, area.bottom - height);
        let hwnd = CreateWindowExW(
            WS_EX_CONTROLPARENT,
            wide(CLASS_NAME).as_ptr(),
            wide(title).as_ptr(),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_CLIPCHILDREN,
            x,
            y,
            width,
            height,
            self.hwnd,
            null_mut(),
            GetModuleHandleW(null()),
            self as *mut App as _,
        );
        if hwnd.is_null() {
            self.notice = "보조 창을 열지 못했습니다.".into();
            self.update_status();
            return;
        }
        self.panel.arrange();
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        SetFocus(GetDlgItem(
            hwnd,
            match self.panel.kind {
                Kind::Bookmarks => LIST,
                Kind::Help => BODY,
                Kind::Preview => OPEN,
            },
        ));
    }
    pub(super) unsafe fn show_bookmarks(&mut self) {
        match bookmarks::load() {
            Ok(entries) => self.open_panel(Panel {
                entries,
                ..Default::default()
            }),
            Err(e) => {
                self.notice = e;
                self.update_status();
            }
        }
    }
    pub(super) unsafe fn show_help(&mut self) {
        self.open_panel(Panel {
            kind: Kind::Help,
            ..Default::default()
        });
    }
    pub(super) unsafe fn show_preview(&mut self) {
        if self.panel.kind == Kind::Preview && !self.panel.hwnd.is_null() {
            self.panel.close();
            return;
        }
        if !self.rows_current() || self.searching || self.list_frozen || self.drag_active {
            return;
        }
        let Some(item) = self.selected() else { return };
        let Some(path) = self.result_path(item) else {
            return;
        };
        let Some(engine) = self.engine.as_ref() else {
            return;
        };
        let [name, folder, size, _, modified] = row_text(engine.index(), self.rows[item] as usize);
        let details = format!("{size}   ·   수정일 {modified}");
        self.open_panel(Panel {
            kind: Kind::Preview,
            path: path.clone(),
            details,
            folder,
            ..Default::default()
        });
        if self.panel.hwnd.is_null() {
            return;
        }
        SetDlgItemTextW(self.panel.hwnd, LABEL, wide(&name).as_ptr());
        let cancel = self.panel.cancel.clone();
        let events = self.events.clone();
        let task = preview::Worker::request(&mut self.preview_worker, path, cancel, events);
        if task.is_err() {
            SetDlgItemTextW(
                self.panel.hwnd,
                BODY,
                wide("미리보기를 시작하지 못했습니다.").as_ptr(),
            );
        }
    }
    pub(super) unsafe fn preview_ready(&mut self, token: Arc<AtomicBool>, item: preview::Content) {
        let p = &mut self.panel;
        if p.hwnd.is_null() || p.kind != Kind::Preview || !Arc::ptr_eq(&token, &p.cancel) {
            return;
        }
        match item {
            preview::Content::Image(image) => {
                p.image = Some(image);
                ShowWindow(GetDlgItem(p.hwnd, BODY), SW_HIDE);
                ShowWindow(GetDlgItem(p.hwnd, PHOTO), SW_SHOWNA);
            }
            preview::Content::Text(s) | preview::Content::Info(s) => {
                SetDlgItemTextW(p.hwnd, BODY, wide(&s).as_ptr());
                SendDlgItemMessageW(p.hwnd, BODY, EM_SETSEL, 0, 0);
            }
        }
    }

    unsafe fn panel_controls(&self, hwnd: HWND) {
        let ctl = |class: &str, text: &str, flags: u32, id: i32| {
            self.control(class, text, flags, id as usize, hwnd)
        };
        let button = |label: &str, id| {
            ctl("Button", label, WS_TABSTOP | BS_OWNERDRAW as u32, id);
        };
        let text = |s: &str| {
            let box_hwnd = ctl(
                "Edit",
                s,
                WS_TABSTOP
                    | WS_VSCROLL
                    | ES_MULTILINE as u32
                    | ES_READONLY as u32
                    | ES_AUTOVSCROLL as u32,
                BODY,
            );
            SendMessageW(box_hwnd, EM_SETLIMITTEXT, 600000, 0);
            SendMessageW(box_hwnd, EM_SETSEL, 0, 0);
        };
        let label = |s: &str, id| {
            ctl("Static", s, SS_NOPREFIX | SS_ENDELLIPSIS, id);
        };
        match self.panel.kind {
            Kind::Bookmarks => {
                label("즐겨찾기    ·    두 번 클릭하거나 Enter로 열기", LABEL);
                ctl(
                    "ListBox",
                    "",
                    WS_BORDER
                        | WS_TABSTOP
                        | WS_VSCROLL
                        | LBS_NOTIFY as u32
                        | LBS_NOINTEGRALHEIGHT as u32,
                    LIST,
                );
                label("", DETAILS);
                ctl(
                    "Edit",
                    "",
                    WS_TABSTOP | WS_BORDER | ES_AUTOHSCROLL as u32,
                    NAME,
                );
                button("열기", OPEN);
                button("이름 변경", RENAME);
                button("삭제", DELETE);
                self.panel.populate(0);
            }
            Kind::Help => {
                label("검색 문법과 단축키", LABEL);
                text(HELP);
            }
            Kind::Preview => {
                label("", LABEL);
                label(&self.panel.details, DETAILS);
                ctl(
                    "Static",
                    &self.panel.folder,
                    SS_NOPREFIX | PATH_ELLIPSIS,
                    FOLDER,
                );
                text("불러오는 중…");
                let image = ctl("Static", "", SS_OWNERDRAW, PHOTO);
                ShowWindow(image, SW_HIDE);
                button("기본 앱으로 열기", OPEN);
            }
        }
        button("닫기", CLOSE);
    }
    unsafe fn panel_action(&mut self, id: i32) {
        let hwnd = self.panel.hwnd;
        if id == CLOSE {
            DestroyWindow(hwnd);
            return;
        }
        if self.panel.kind == Kind::Preview && id == OPEN {
            let path = self.panel.path.clone();
            let events = self.events.clone();
            DestroyWindow(hwnd);
            std::thread::spawn(move || {
                if let Err(error) = platform::open_path(&path) {
                    events.send(AppEvent::Error(error));
                }
            });
            return;
        }
        if self.panel.kind != Kind::Bookmarks {
            return;
        }
        let Some(index) = self.panel.selected() else {
            return;
        };
        if id == OPEN {
            let b = self.panel.entries[index].clone();
            DestroyWindow(hwnd);
            self.initializing = true;
            for (control, value) in [
                (self.regex, b.options.mode == SearchMode::Regex),
                (self.path, b.options.match_path),
                (self.case, b.options.case_sensitive),
            ] {
                SendMessageW(control, BM_SETCHECK, value as usize, 0);
            }
            let kind = match b.options.kind {
                EntryKind::All => 0,
                EntryKind::Files => 1,
                EntryKind::Folders => 2,
            };
            SendMessageW(self.kind, CB_SETCURSEL, kind, 0);
            SetWindowTextW(self.query, wide(&b.query).as_ptr());
            ShowWindow(
                self.clear_query,
                if b.query.is_empty() {
                    SW_HIDE
                } else {
                    SW_SHOWNA
                },
            );
            self.settings.sort = b.options.sort;
            self.settings.descending = b.options.descending;
            self.initializing = false;
            self.sort_indicator();
            self.submit_search();
            SetFocus(self.query);
            return;
        }
        let mut entries = self.panel.entries.clone();
        match id {
            RENAME => {
                let new = control_text(GetDlgItem(hwnd, NAME));
                let new = new.trim();
                if new.is_empty()
                    || entries
                        .iter()
                        .enumerate()
                        .any(|(i, e)| i != index && e.title == new)
                {
                    SetDlgItemTextW(
                        hwnd,
                        DETAILS,
                        wide("비어 있거나 이미 사용 중인 이름입니다.").as_ptr(),
                    );
                    return;
                }
                entries[index].title = new.into();
            }
            DELETE => {
                if MessageBoxW(
                    hwnd,
                    wide("선택한 즐겨찾기를 삭제할까요? 원본 파일은 그대로 유지됩니다.").as_ptr(),
                    wide("즐겨찾기 삭제").as_ptr(),
                    MB_YESNO | MB_DEFBUTTON2 | MB_ICONQUESTION,
                ) != IDYES
                {
                    return;
                }
                entries.remove(index);
            }
            _ => return,
        }
        match bookmarks::save(&entries) {
            Ok(()) => {
                self.panel.entries = entries;
                self.panel.populate(index);
                SetFocus(GetDlgItem(hwnd, LIST));
            }
            Err(err) => {
                SetDlgItemTextW(hwnd, DETAILS, wide(&err).as_ptr());
            }
        }
    }
    pub(super) unsafe fn panel_keyboard(&mut self, msg: &MSG) -> bool {
        if msg.message != WM_KEYDOWN {
            return false;
        }
        let key = msg.wParam as u16;
        if key == VK_ESCAPE || (key == VK_SPACE && self.panel.kind == Kind::Preview) {
            if msg.lParam & (1 << 30) == 0 {
                self.panel.close();
            }
            return true;
        }
        if key == VK_RETURN && self.panel.kind != Kind::Help {
            let id = GetDlgCtrlID(GetFocus());
            let action = match id {
                NAME => RENAME,
                OPEN | RENAME | DELETE | CLOSE => id,
                _ => OPEN,
            };
            self.panel_action(action);
            return true;
        }
        false
    }
}

pub(super) unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let create = &*(l as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut App;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, w, l);
    }
    let app = &mut *ptr;
    match msg {
        WM_CREATE => {
            app.panel.hwnd = hwnd;
            App::dark_title(hwnd);
            app.panel_controls(hwnd);
            app.panel
                .set_font(app.settings.font_size, GetDpiForWindow(hwnd));
        }
        WM_GETMINMAXINFO => {
            let sizes = &mut *(l as *mut MINMAXINFO);
            let dpi = GetDpiForWindow(hwnd).max(96) as i32;
            sizes.ptMinTrackSize = POINT {
                x: 470 * dpi / 96,
                y: 360 * dpi / 96,
            };
        }
        WM_SIZE => app.panel.arrange(),
        WM_DPICHANGED => {
            app.panel.set_font(app.settings.font_size, w as u32 & 65535);
            let r = &*(l as *const RECT);
            SetWindowPos(
                hwnd,
                null_mut(),
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        WM_COMMAND => {
            let id = (w & 65535) as i32;
            let note = (w >> 16) as u32;
            if id == LIST && note == LBN_SELCHANGE {
                app.panel.reflect();
            } else if id == LIST && note == LBN_DBLCLK {
                app.panel_action(OPEN);
            } else if note == BN_CLICKED && matches!(id, CLOSE | OPEN | RENAME | DELETE) {
                app.panel_action(id);
            }
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
        }
        WM_DESTROY => {
            let preview = app.panel.kind == Kind::Preview;
            app.panel.cancel.store(true, Ordering::Release);
            if preview && let Some(worker) = &app.preview_worker {
                worker.interrupt();
            }
            app.panel.image = None;
            SetFocus(if preview { app.list } else { app.query });
        }
        WM_NCDESTROY => {
            let font = app.panel.font;
            app.panel = Panel::default();
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            let result = DefWindowProcW(hwnd, msg, w, l);
            if !font.is_null() {
                DeleteObject(font);
            }
            return result;
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN if GetDlgCtrlID(l as HWND) != BODY => {
            SetTextColor(w as HDC, FG);
            SetBkColor(w as HDC, BG);
            return app.background as isize;
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX | WM_CTLCOLORSTATIC => {
            SetTextColor(w as HDC, FG);
            SetBkColor(w as HDC, INPUT_BG);
            return app.input_background as isize;
        }
        WM_DRAWITEM if w == PHOTO as usize => {
            let draw = &*(l as *const DRAWITEMSTRUCT);
            let r = draw.rcItem;
            search_chrome::fill(draw.hDC, &r, INPUT_BG);
            if let Some(pic) = &app.panel.image {
                let scale = (r.right as f64 / pic.width as f64)
                    .min(r.bottom as f64 / pic.height as f64)
                    .min(1.);
                let (width, height) = (
                    (pic.width as f64 * scale).max(1.) as i32,
                    (pic.height as f64 * scale).max(1.) as i32,
                );
                let mut info: BITMAPINFO = zeroed();
                info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
                info.bmiHeader.biWidth = pic.width;
                info.bmiHeader.biHeight = -pic.height;
                info.bmiHeader.biBitCount = 32;
                info.bmiHeader.biPlanes = 1;
                SetStretchBltMode(draw.hDC, HALFTONE);
                StretchDIBits(
                    draw.hDC,
                    (r.right - width) / 2,
                    (r.bottom - height) / 2,
                    width,
                    height,
                    0,
                    0,
                    pic.width,
                    pic.height,
                    pic.pixels.as_ptr().cast(),
                    &info,
                    DIB_RGB_COLORS,
                    SRCCOPY,
                );
            }
            return 1;
        }
        WM_DRAWITEM => {
            app.draw_button(l);
            return 1;
        }
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    0
}
