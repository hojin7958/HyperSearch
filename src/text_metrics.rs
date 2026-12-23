//! Measure simple file labels once per font. All other text stays with GDI's
//! shaping, clipping and ellipsis rules, including decomposed Hangul and emoji.
use super::*;

#[derive(Default)]
pub(super) struct Advances {
    ascii: Option<Box<[i32; 95]>>,
    hangul: Option<i32>,
}

impl Advances {
    pub(super) unsafe fn from_dc(dc: HDC) -> Self {
        let advance = |v: &ABC| v.abcA + v.abcB as i32 + v.abcC;
        let mut letters = [ABC::default(); 95];
        if GetCharABCWidthsW(dc, 32, 126, letters.as_mut_ptr()) == 0 {
            return Self::default();
        }
        let widths = Box::new(letters.map(|v| advance(&v)));
        // A fallback font can have different advances. Use the short path for
        // composed Korean only when the selected font covers the entire block
        // with one width. The temporary ABC data is dropped after installation.
        let mut syllables = vec![ABC::default(); 0xd7a4 - 0xac00];
        let ok = GetCharABCWidthsW(dc, 0xac00, 0xd7a3, syllables.as_mut_ptr());
        let full = advance(&syllables[0]);
        let uniform = ok != 0 && full > 0 && syllables.iter().all(|v| advance(v) == full);
        let supported = uniform
            && (0xac00u16..=0xd7a3).step_by(512).all(|start| {
                let mut glyphs = [0u16; 512];
                let chars: [u16; 512] = std::array::from_fn(|i| start + i as u16);
                let n = (0xd7a4 - start).min(512) as usize;
                GetGlyphIndicesW(
                    dc,
                    chars.as_ptr(),
                    n as i32,
                    glyphs.as_mut_ptr(),
                    GGI_MARK_NONEXISTING_GLYPHS,
                ) == n as u32
                    && !glyphs[..n].contains(&0xffff)
            });
        Self {
            ascii: widths.iter().all(|n| *n > 0).then_some(widths),
            hangul: supported.then_some(full),
        }
    }

    pub(super) fn measure(
        &self,
        label: RECT,
        original: &[u16],
        matches: &[Range<usize>],
        font: HFONT,
        dpi: u32,
        align_right: bool,
    ) -> Option<CellTextLayout> {
        let widths = self.ascii.as_ref()?;
        let width = label.right - label.left;
        let dots = 3 * widths[(b'.' - b' ') as usize];
        let mut total = 0;
        let mut visible = 0;
        let mut prefix_width = 0;
        let mut highlights = Vec::with_capacity(matches.len());
        let mut pending = matches.iter().peekable();
        let mut start = 0;
        for (i, &c) in original.iter().enumerate() {
            if let Some(m) = pending.peek()
                && i == m.start
            {
                start = total;
            }
            total += match c {
                32..=126 => widths[(c - 32) as usize],
                0xac00..=0xd7a3 => self.hangul?,
                _ => return None,
            };
            if total + dots <= width {
                visible = i + 1;
                prefix_width = total;
            }
            if let Some(m) = pending.peek()
                && i + 1 == m.end
            {
                highlights.push(start..total);
                pending.next();
            }
        }
        if pending.next().is_some() {
            return None;
        }
        let shortened = if total > width {
            if visible == 0 {
                return None;
            }
            let mut s = Vec::with_capacity(visible + 3);
            s.extend_from_slice(&original[..visible]);
            s.extend_from_slice(&[46; 3]);
            total = prefix_width + dots;
            highlights.retain_mut(|m| {
                m.end = m.end.min(prefix_width);
                m.start < m.end
            });
            Some(s.into_boxed_slice())
        } else {
            None
        };
        Some(CellTextLayout {
            font,
            dpi,
            width,
            shortened,
            highlights: highlights.into_boxed_slice(),
            x_offset: if align_right {
                (width - total).max(0)
            } else {
                0
            },
        })
    }
}

// Name highlights draw the same label in several clipped passes. Share the
// glyph translation for short runs of simple, already composed syllables.
pub(super) unsafe fn glyphs(dc: HDC, text: &[u16], out: &mut [u16]) -> bool {
    text.len() <= out.len()
        && text.iter().any(|c| matches!(c, 0xac00..=0xd7a3))
        && text
            .iter()
            .all(|c| matches!(*c, 32..=126 | 0xac00..=0xd7a3))
        && GetGlyphIndicesW(
            dc,
            text.as_ptr(),
            text.len() as i32,
            out.as_mut_ptr(),
            GGI_MARK_NONEXISTING_GLYPHS,
        ) == text.len() as u32
        && !out[..text.len()].contains(&0xffff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_filename_highlights_and_ellipsis_match_windows() {
        unsafe {
            let dc = CreateCompatibleDC(null_mut());
            assert!(!dc.is_null());
            for height in [12, 24, 48] {
                let font = App::create_font(-height);
                let old = SelectObject(dc, font);
                let advances = Advances::from_dc(dc);
                for s in [
                    "report.2026.xlsx",
                    r"C:\2026\월간 보고서 (1)",
                    "12.4 MB",
                    "가A.가 & Jj%Z-12",
                    "2026-12-19 14:50",
                ] {
                    let raw: Vec<_> = s.encode_utf16().collect();
                    let matches: Vec<_> = (0..raw.len()).step_by(2).map(|i| i..i + 1).collect();
                    for width in [24, 49, 85, 140, 242, 387, 710] {
                        let rect = RECT {
                            left: 3,
                            top: 0,
                            right: 3 + width,
                            bottom: height + 10,
                        };
                        // Unavailable fonts and very narrow columns take the
                        // native route. Compare every optimized layout.
                        if let Some(fast) = advances.measure(rect, &raw, &matches, font, 96, true) {
                            let reference =
                                CellTextLayout::measure(dc, rect, &raw, &matches, font, 96, true);
                            assert_eq!(fast.shortened, reference.shortened, "{s} {height} {width}");
                            assert_eq!(
                                fast.highlights, reference.highlights,
                                "{s} {height} {width}"
                            );
                            assert_eq!(fast.x_offset, reference.x_offset, "{s} {height} {width}");
                        }
                    }
                }
                for s in ["보고", "파일📄", "文書", "A\u{0301}", "a\tb"] {
                    let raw: Vec<_> = s.encode_utf16().collect();
                    assert!(
                        advances
                            .measure(
                                RECT {
                                    right: 1000,
                                    ..Default::default()
                                },
                                &raw,
                                &[],
                                font,
                                96,
                                false
                            )
                            .is_none()
                    );
                    assert!(!glyphs(dc, &raw, &mut [0u16; 512]));
                }
                SelectObject(dc, old);
                DeleteObject(font);
            }
            DeleteDC(dc);
        }
    }
}
