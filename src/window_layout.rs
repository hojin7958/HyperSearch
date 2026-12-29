//! Compute the initial child bounds before creating the native windows.
//! Use the same geometry when the font, DPI or window size changes.
use super::*;

#[derive(Clone, Copy, Default)]
pub(super) struct Placement {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub hidden: bool,
}
pub(super) struct Layout {
    client: (i32, i32),
    grow: i32,
    pub list_width: i32,
    items: Vec<(usize, Placement)>,
}

impl Layout {
    pub(super) unsafe fn new(app: &App) -> Self {
        let mut r = RECT::default();
        GetClientRect(app.hwnd, &mut r);
        let dpi = app.dpi as f32 / 96.;
        let s = |x: i32| (x as f32 * dpi).round() as i32;
        let pad = s(14);
        let gap = s(9);
        let (widths, text_height) = app.toolbar_metrics();
        let full_tools = widths[3..7].iter().sum::<i32>() + gap * 4;
        let compact = r.right < full_tools + pad * 2 + s(300);
        let tools = if compact {
            widths[3] + widths[6] + widths[7] + gap * 3
        } else {
            full_tools
        };
        let minimum = tools + pad * 2 + s(196);
        let width = r.right.max(minimum);
        let query_height = (text_height + s(2)).max(s(14));
        let frame_height = s(38).max(query_height + s(10));
        let query_width = width - pad * 2 - tools;
        let list_width = width - pad * 2;
        let mut items = Vec::with_capacity(13);
        let mut add = |id, x, y, width, height, hidden| {
            items.push((
                id,
                Placement {
                    x,
                    y,
                    width,
                    height,
                    hidden,
                },
            ))
        };
        add(QUERY_FRAME, pad, pad, query_width, frame_height, false);
        add(
            QUERY,
            pad + s(32),
            pad + (frame_height - query_height) / 2,
            (query_width - s(60)).max(1),
            query_height,
            false,
        );
        add(
            CLEAR_QUERY,
            pad + query_width - s(27),
            pad + s(3),
            s(22),
            frame_height - s(6),
            app.settings.query.is_empty(),
        );
        let mut x = pad + query_width + gap;
        let controls = [REGEX, PATH, CASE, KIND, REFRESH, FAST, SETTINGS, INDEX_MENU];
        let filter_top = pad + frame_height + s(5);
        let filter_height = text_height.max(s(18)) + s(8);
        let mut left = pad;
        for i in 0..3 {
            add(
                controls[i],
                left,
                filter_top,
                widths[i],
                filter_height,
                false,
            );
            left += widths[i] + s(18);
        }
        for i in [3, 4, 5, 7, 6] {
            let hidden = match controls[i] {
                REFRESH | FAST => compact,
                INDEX_MENU => !compact,
                _ => false,
            };
            add(
                controls[i],
                x,
                pad,
                widths[i],
                if controls[i] == KIND {
                    s(240)
                } else {
                    frame_height
                },
                hidden,
            );
            if !hidden {
                x += widths[i] + gap
            }
        }
        let top = filter_top + filter_height + s(6);
        let status_height = s(36).max(text_height + s(10));
        add(
            RESULTS,
            pad,
            top,
            list_width,
            (r.bottom - top - status_height).max(20),
            false,
        );
        add(
            STATUS,
            pad,
            r.bottom - status_height,
            list_width,
            status_height,
            false,
        );
        Self {
            client: (r.right, r.bottom),
            grow: width - r.right,
            list_width,
            items,
        }
    }

    fn position(&self, id: usize) -> Placement {
        self.items
            .iter()
            .find(|(key, _)| *key == id)
            .expect("main control position")
            .1
    }

    pub(super) unsafe fn control(
        &self,
        app: &App,
        class: &str,
        text: &str,
        style: u32,
        id: usize,
    ) -> HWND {
        app.control_at(class, text, style, id, app.hwnd, self.position(id))
    }

    pub(super) unsafe fn apply(&self, app: &mut App, initial: bool) {
        if self.grow > 0 {
            // A larger saved font may require a wider window. WM_SIZE
            // recalculates the responsive toolbar after the resize.
            let mut outer = RECT::default();
            GetWindowRect(app.hwnd, &mut outer);
            if SetWindowPos(
                app.hwnd,
                null_mut(),
                0,
                0,
                outer.right - outer.left + self.grow,
                outer.bottom - outer.top,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            ) != 0
            {
                return;
            }
        }
        app.last_layout = self.client;
        // The native combo accepts a drop-down height and chooses its own
        // closed height. Center that actual height within the search frame.
        let mut combo = RECT::default();
        GetWindowRect(app.kind, &mut combo);
        let offset = (self.position(QUERY_FRAME).height - (combo.bottom - combo.top)) / 2;
        let paint = i32::from(!app.initializing);
        for &(id, mut p) in &self.items {
            if initial && id != KIND {
                continue;
            }
            let control = GetDlgItem(app.hwnd, id as i32);
            if matches!(id, REFRESH | FAST | INDEX_MENU) {
                let visible = GetWindowLongW(control, GWL_STYLE) as u32 & WS_VISIBLE != 0;
                if visible == p.hidden {
                    ShowWindow(control, if p.hidden { SW_HIDE } else { SW_SHOWNA });
                }
                if p.hidden {
                    continue;
                }
            }
            if id == KIND {
                p.y += offset;
            }
            MoveWindow(control, p.x, p.y, p.width, p.height, paint);
        }
        if !initial {
            app.fit_columns(self.list_width);
        }
    }
}
