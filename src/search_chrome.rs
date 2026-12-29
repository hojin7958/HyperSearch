//! Drawing for the native search bar, result headers and status line.
use super::*;

pub(super) fn count(value: usize) -> String {
    let mut text = value.to_string();
    let mut end = text.len();
    while end > 3 {
        end -= 3;
        text.insert(end, ',');
    }
    text
}

pub(super) unsafe fn fill(dc: HDC, rect: &RECT, color: COLORREF) {
    let brush = GetStockObject(DC_BRUSH) as HBRUSH;
    SetDCBrushColor(dc, color);
    FillRect(dc, rect, brush);
}

pub(super) unsafe fn rounded(dc: HDC, r: RECT, surface: COLORREF, edge: COLORREF, diameter: i32) {
    let saved = SaveDC(dc);
    fill(dc, &r, BG);
    SelectObject(dc, GetStockObject(DC_BRUSH));
    SelectObject(dc, GetStockObject(DC_PEN));
    SetDCBrushColor(dc, surface);
    SetDCPenColor(dc, edge);
    RoundRect(dc, r.left, r.top, r.right, r.bottom, diameter, diameter);
    RestoreDC(dc, saved);
}
unsafe fn line(dc: HDC, x1: i32, y1: i32, x2: i32, y2: i32) {
    MoveToEx(dc, x1, y1, null_mut());
    LineTo(dc, x2, y2);
}

pub(super) unsafe fn chevron(dc: HDC, x: i32, y: i32, size: i32, down: bool, color: COLORREF) {
    let saved = SaveDC(dc);
    let pen = CreatePen(PS_SOLID, (size / 2).max(1), color);
    SelectObject(dc, pen);
    let half = if down { size / 2 } else { -size / 2 };
    line(dc, x - size, y - half, x, y + half);
    LineTo(dc, x + size, y - half);
    RestoreDC(dc, saved);
    DeleteObject(pen);
}

unsafe fn label(dc: HDC, mut rect: RECT, value: &str, color: COLORREF, align: u32) {
    if rect.right <= rect.left {
        return;
    }
    SetTextColor(dc, color);
    let text = wide(value);
    DrawTextW(dc, text.as_ptr(), -1, &mut rect, LABEL_FLAGS | align);
}

unsafe fn width(dc: HDC, value: &str) -> i32 {
    let text = wide(value);
    let mut size = SIZE::default();
    GetTextExtentPoint32W(dc, text.as_ptr(), (text.len() - 1) as i32, &mut size);
    size.cx
}

// Measure each status segment once. The usual short strings can be painted
// in one GDI call. Keep Windows' ellipsis handling when space runs out.
unsafe fn status_part(
    dc: HDC,
    rect: RECT,
    text: &str,
    color: COLORREF,
    height: i32,
    right: bool,
    reserve: i32,
) -> i32 {
    if rect.left >= rect.right || text.is_empty() {
        return 0;
    }
    let chars = wide(text);
    let n = (chars.len() - 1) as i32;
    let mut size = SIZE::default();
    GetTextExtentPoint32W(dc, chars.as_ptr(), n, &mut size);
    if right && size.cx + reserve >= rect.right - rect.left {
        return 0;
    }
    SetTextColor(dc, color);
    if n < 8192 && size.cx <= rect.right - rect.left {
        let x = if right {
            rect.right - size.cx
        } else {
            rect.left
        };
        ExtTextOutW(
            dc,
            x,
            rect.top + (rect.bottom - rect.top - height) / 2,
            ETO_CLIPPED,
            &rect,
            chars.as_ptr(),
            n as u32,
            null(),
        );
    } else {
        let mut rect = rect;
        DrawTextW(dc, chars.as_ptr(), n, &mut rect, LABEL_FLAGS | DT_LEFT);
    }
    size.cx
}

pub(super) fn sort_column(sort: SortField) -> usize {
    match sort {
        SortField::Name => 0,
        SortField::Path => 1,
        SortField::Size => 2,
        SortField::Created => 3,
        SortField::Modified => 4,
    }
}

pub(super) fn regex_error(message: &str) -> &str {
    match message
        .lines()
        .last()
        .unwrap_or("")
        .trim_start_matches("error: ")
    {
        "unclosed character class" => "대괄호를 ]로 닫아 주세요.",
        "unclosed group" => "괄호를 )로 닫아 주세요.",
        "unopened group" => "여는 괄호가 빠졌습니다.",
        "invalid character class range, the start must be <= the end" => {
            "문자 범위의 시작과 끝을 확인하세요."
        }
        "repetition operator missing expression" => "반복 기호 앞에 검색할 문자를 입력하세요.",
        "incomplete escape sequence, reached end of pattern prematurely" => {
            "역슬래시 뒤에 문자를 입력하세요."
        }
        detail => detail,
    }
}

pub(super) fn input_error(notice: &str) -> bool {
    notice.starts_with("정규식 오류") || notice.starts_with("필터 오류")
}

impl App {
    pub(super) fn px(&self, dip: i32) -> i32 {
        (dip * self.dpi as i32 + 48) / 96
    }

    pub(super) unsafe fn draw_query_frame(&self, draw: &DRAWITEMSTRUCT) {
        let dc = draw.hDC;
        let saved = SaveDC(dc);
        let r = draw.rcItem;
        let active = GetFocus() == self.query || GetFocus() == self.clear_query;
        let accent = if input_error(&self.notice) {
            ERROR_TEXT
        } else if active {
            ACCENT
        } else {
            EDGE
        };
        rounded(dc, r, INPUT_BG, accent, self.px(12));
        let x = r.left + self.px(15);
        let y = (r.top + r.bottom) / 2 - self.px(1);
        let radius = self.px(5);
        let pen = CreatePen(PS_SOLID, self.px(1), if active { accent } else { MUTED });
        SelectObject(dc, pen);
        SelectObject(dc, GetStockObject(NULL_BRUSH));
        Ellipse(dc, x - radius, y - radius, x + radius, y + radius);
        line(
            dc,
            x + self.px(3),
            y + self.px(3),
            x + self.px(8),
            y + self.px(8),
        );
        RestoreDC(dc, saved);
        DeleteObject(pen);
    }

    pub(super) unsafe fn draw_clear_query(&self, draw: &DRAWITEMSTRUCT) {
        let dc = draw.hDC;
        let saved = SaveDC(dc);
        let r = draw.rcItem;
        let pressed = draw.itemState & ODS_SELECTED != 0;
        let active = draw.itemState & (ODS_FOCUS | ODS_HOTLIGHT) != 0;
        fill(
            dc,
            &r,
            if pressed {
                SELECTION
            } else if active {
                HOVER
            } else {
                INPUT_BG
            },
        );
        let x = (r.left + r.right) / 2;
        let y = (r.top + r.bottom) / 2;
        let s = self.px(4);
        let pen = CreatePen(PS_SOLID, self.px(1), if active { FG } else { MUTED });
        SelectObject(dc, pen);
        line(dc, x - s, y - s, x + s + 1, y + s + 1);
        line(dc, x + s, y - s, x - s - 1, y + s + 1);
        if draw.itemState & ODS_FOCUS != 0 {
            DrawFocusRect(dc, &r);
        }
        RestoreDC(dc, saved);
        DeleteObject(pen);
    }

    pub(super) unsafe fn draw_header(&self, draw: &NMCUSTOMDRAW) -> LRESULT {
        let dc = draw.hdc;
        match draw.dwDrawStage {
            CDDS_PREPAINT => (CDRF_NOTIFYITEMDRAW | CDRF_NOTIFYPOSTPAINT) as isize,
            CDDS_ITEMPREPAINT => {
                let column = draw.dwItemSpec;
                let Some(title) = COLUMNS.get(column) else {
                    return CDRF_DODEFAULT as isize;
                };
                let saved = SaveDC(dc);
                let active = column == sort_column(self.settings.sort);
                let r = draw.rc;
                let background = if draw.uItemState & (CDIS_HOT | CDIS_SELECTED) != 0 {
                    HOVER
                } else {
                    0x00322722
                };
                fill(dc, &r, background);
                fill(
                    dc,
                    &RECT {
                        left: r.right - 1,
                        ..r
                    },
                    EDGE,
                );
                let mut text = r;
                text.left += self.px(7);
                text.right -= self.px(7);
                if active && text.right - text.left > self.px(14) {
                    chevron(
                        dc,
                        text.right - self.px(5),
                        (r.top + r.bottom) / 2,
                        self.px(4),
                        self.settings.descending,
                        ACCENT,
                    );
                    text.right -= self.px(17);
                }
                SelectObject(dc, self.font);
                SetBkMode(dc, TRANSPARENT as i32);
                label(
                    dc,
                    text,
                    title,
                    if active { ACCENT } else { FG },
                    if column == 2 { DT_RIGHT } else { DT_LEFT },
                );
                RestoreDC(dc, saved);
                CDRF_SKIPDEFAULT as isize
            }
            CDDS_POSTPAINT => {
                let header = draw.hdr.hwndFrom;
                let mut last = RECT::default();
                if SendMessageW(
                    header,
                    HDM_GETITEMRECT,
                    COLUMNS.len() - 1,
                    &mut last as *mut _ as isize,
                ) != 0
                {
                    let mut rest = RECT::default();
                    GetClientRect(header, &mut rest);
                    rest.left = last.right;
                    if rest.left < rest.right {
                        FillRect(dc, &rest, self.input_background);
                    }
                }
                CDRF_DODEFAULT as isize
            }
            _ => CDRF_DODEFAULT as isize,
        }
    }

    // Only fit the original defaults. A user's divider drag turns these into
    // explicit widths, which are preserved across resizes and restarts.
    pub(super) unsafe fn column_widths(&self, list_width: i32) -> [i32; 5] {
        if self.settings.column_widths != Settings::DEFAULT_COLUMNS {
            return self.settings.column_widths;
        }
        let scale = (self.settings.font_size / 9.0).max(1.0);
        let scaled = |dip: i32| self.px((dip as f32 * scale).round() as i32);
        let dc = GetDC(self.list);
        let old = SelectObject(dc, self.font);
        let date = self.px(20) + width(dc, "2026-12-30 23:59");
        let size = self.px(18) + width(dc, "999.9 MB");
        SelectObject(dc, old);
        ReleaseDC(self.list, dc);
        // Keep the table stable as vertical scrolling appears and disappears.
        let available = list_width - GetSystemMetricsForDpi(SM_CXVSCROLL, self.dpi);
        let date = date.max(self.px(138));
        let size = size.max(self.px(80));
        let mut widths = [scaled(180), scaled(200), size, date, date];
        let spare = (available - widths.iter().sum::<i32>()).max(0);
        widths[0] += spare * 2 / 5;
        widths[1] += spare - spare * 2 / 5;
        widths
    }
    pub(super) unsafe fn fit_columns(&self, list_width: i32) {
        if self.settings.column_widths != Settings::DEFAULT_COLUMNS {
            return;
        }
        for (i, width) in self.column_widths(list_width).into_iter().enumerate() {
            if SendMessageW(self.list, LVM_GETCOLUMNWIDTH, i, 0) as i32 != width {
                SendMessageW(self.list, LVM_SETCOLUMNWIDTH, i, width as isize);
            }
        }
    }

    pub(super) unsafe fn header_height(&self) -> i32 {
        let header = SendMessageW(self.list, LVM_GETHEADER, 0, 0) as HWND;
        let mut rect = RECT::default();
        GetWindowRect(header, &mut rect);
        rect.bottom - rect.top
    }

    // Common Controls may draw header dividers down through unused rows.
    // Clear just the part beneath the last item before adding the empty state.
    pub(super) unsafe fn draw_list_tail(&self, dc: HDC) {
        let mut area = RECT::default();
        GetClientRect(self.list, &mut area);
        if self.rows.is_empty() {
            area.top = self.header_height();
        } else {
            let top = SendMessageW(self.list, LVM_GETTOPINDEX, 0, 0) as usize;
            let visible = SendMessageW(self.list, LVM_GETCOUNTPERPAGE, 0, 0) as usize;
            if self.rows.len() > top + visible + 1 {
                return;
            }
            let mut last = RECT::default();
            last.left = LVIR_BOUNDS as i32;
            if SendMessageW(
                self.list,
                LVM_GETITEMRECT,
                self.rows.len() - 1,
                &mut last as *mut _ as isize,
            ) == 0
            {
                return;
            }
            area.top = last.bottom;
        }
        if area.top < area.bottom {
            FillRect(dc, &area, self.background);
        }
        if self.rows.is_empty() {
            self.draw_empty(dc, area);
        }
    }

    unsafe fn draw_empty(&self, dc: HDC, mut r: RECT) {
        let regex = self.notice.starts_with("정규식 오류");
        let (title, detail) = if regex {
            ("정규식을 확인하세요", regex_error(&self.notice))
        } else if let Some(details) = self.notice.strip_prefix("필터 오류 · ") {
            ("검색 조건을 확인하세요", details)
        } else if self.engine.is_none() || self.searching || self.list_frozen {
            return;
        } else if !self.settings.query.is_empty() || self.settings.kind != EntryKind::All {
            (
                "검색 결과가 없습니다",
                "검색어를 줄이거나 검색 옵션을 확인하세요.",
            )
        } else {
            ("표시할 파일이 없습니다", "설정에서 검색 폴더를 확인하세요.")
        };
        let saved = SaveDC(dc);
        let middle = (r.top + r.bottom) / 2;
        let gap = self.px(4);
        r.left += self.px(12);
        r.right -= self.px(12);
        r.top = middle - self.text_height - gap;
        r.bottom = middle - gap;
        SelectObject(dc, self.font);
        SetBkMode(dc, TRANSPARENT as i32);
        label(
            dc,
            r,
            title,
            if input_error(&self.notice) {
                ERROR_TEXT
            } else {
                FG
            },
            DT_CENTER,
        );
        OffsetRect(&mut r, 0, self.text_height + gap * 2);
        label(dc, r, detail, MUTED, DT_CENTER);
        RestoreDC(dc, saved);
    }

    pub(super) unsafe fn draw_status(&self, draw: &DRAWITEMSTRUCT) {
        let dc = draw.hDC;
        let saved = SaveDC(dc);
        let mut r = draw.rcItem;
        FillRect(dc, &r, self.background);
        fill(
            dc,
            &RECT {
                bottom: r.top + 1,
                ..r
            },
            EDGE,
        );
        SelectObject(dc, self.font);
        SetBkMode(dc, TRANSPARENT as i32);
        let text = self.status_text.borrow();
        let mut parts = text.splitn(4, "  ·  ");
        let first = parts.next().unwrap_or("");
        let elapsed = parts.next();
        let detail = parts.next();
        let hotkey = parts.next();
        let gutter = self.px(14);
        r.left += self.px(4);
        r.right -= self.px(4);
        let color = if input_error(first) { ERROR_TEXT } else { FG };
        let left =
            |r: RECT, s: &str, color| status_part(dc, r, s, color, self.text_height, false, 0);
        r.left += left(r, first, color) + gutter;
        if let Some(elapsed) = elapsed {
            r.left += left(r, elapsed, ACCENT) + gutter;
        }
        if let Some(hotkey) = hotkey {
            let key_width = status_part(dc, r, hotkey, MUTED, self.text_height, true, self.px(120));
            if key_width > 0 {
                r.right -= key_width + gutter;
            }
        }
        if let Some(detail) = detail {
            left(r, detail, MUTED);
        }
        RestoreDC(dc, saved);
    }
}
