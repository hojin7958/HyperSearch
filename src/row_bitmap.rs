//! A single reusable offscreen line for the first page of the virtual list.
//! Cache nonempty four-pixel blocks with a 16-bit offset per block.
//! Rendering happens in our own DIB, never by reading pixels back from a window.
use super::*;

const MAX_LINE_PIXELS: usize = 65_536;
const MAX_LINE_BYTES: usize = 32 * 1024;
pub(super) const MAX_LINES: usize = 48;

#[derive(Clone, Copy, PartialEq)]
pub(super) struct LineKey {
    pub widths: [i32; 5],
    pub width: i32,
    pub height: i32,
    pub icon: Option<i32>,
}

pub(super) struct CachedLine {
    key: LineKey,
    background: u32,
    positions: Box<[u16]>,
    colors: Box<[[u32; 4]]>,
}
impl CachedLine {
    pub(super) fn bytes(&self) -> usize {
        std::mem::size_of_val(&*self.positions) + std::mem::size_of_val(&*self.colors)
    }
    fn encode(key: LineKey, pixels: &[u32]) -> Option<Self> {
        // The first pixel can be part of an icon. Prefer a majority of
        // three edge samples so one outlier doesn't fill the run budget.
        let background = match pixels {
            [_, a, b, ..] if a == b => *a,
            [first, ..] => *first,
            [] => return None,
        };
        // The surface width is a multiple of four. Keeping offsets separate
        // avoids padding each block and permits a single vector copy on replay.
        let (blocks, tail) = pixels.as_chunks::<4>();
        if !tail.is_empty() || pixels.len() > MAX_LINE_PIXELS {
            return None;
        }
        const CAPACITY: usize = MAX_LINE_BYTES / (size_of::<u16>() + size_of::<[u32; 4]>());
        let mut positions = Vec::with_capacity(CAPACITY);
        let mut colors = Vec::with_capacity(CAPACITY);
        for (i, &block) in blocks.iter().enumerate() {
            if block != [background; 4] {
                if positions.len() == CAPACITY {
                    return None;
                }
                positions.push(i as u16);
                colors.push(block);
            }
        }
        Some(Self {
            key,
            background,
            positions: positions.into_boxed_slice(),
            colors: colors.into_boxed_slice(),
        })
    }
    pub(super) fn matches(&self, key: LineKey) -> bool {
        self.key == key
    }
    fn decode(&self, pixels: &mut [u32]) {
        pixels.fill(self.background);
        let (blocks, _) = pixels.as_chunks_mut::<4>();
        for (&pos, &color) in self.positions.iter().zip(self.colors.iter()) {
            blocks[pos as usize] = color;
        }
    }
}

pub(super) struct Surface {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u32,
    width: i32,
    height: i32,
}
impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
        }
    }
}

impl Surface {
    unsafe fn new(dc: HDC, width: i32, height: i32) -> Option<Self> {
        let mut info = BITMAPINFO::default();
        info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = width;
        info.bmiHeader.biHeight = -height;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        let mut bits = null_mut();
        let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bitmap.is_null() {
            return None;
        }
        let dc = CreateCompatibleDC(dc);
        if dc.is_null() {
            DeleteObject(bitmap);
            return None;
        }
        let old = SelectObject(dc, bitmap);
        if old.is_null() {
            DeleteDC(dc);
            DeleteObject(bitmap);
            return None;
        }
        Some(Self {
            dc,
            bitmap,
            old,
            bits: bits.cast(),
            width,
            height,
        })
    }

    // GDI must finish all batched reads/writes before accessing a DIB directly.
    unsafe fn pixels(&mut self) -> &mut [u32] {
        GdiFlush();
        std::slice::from_raw_parts_mut(self.bits, (self.width * self.height) as usize)
    }

    // Batch GDI commands on a small DIB before encoding new lines. Flushing
    // between individual rows is costly on a cold list. Keep a single surface
    // bounded to 8 x 256 KiB, even with a maximized window or large fonts.
    pub(super) unsafe fn page(
        slot: &mut Option<Self>,
        dest: HDC,
        lines: &[(i32, Rc<DisplayRow>, LineKey)],
        paint: impl Fn(HDC, RECT, &DisplayRow, LineKey),
    ) -> bool {
        let Some((_, _, key)) = lines.first() else {
            return true;
        };
        let width = (key.width + 3) & !3;
        let h = key.height;
        if width <= 0 || h <= 0 || width as usize * h as usize > MAX_LINE_PIXELS {
            return false;
        }
        const BATCH: usize = 8;
        let height = h * BATCH as i32;
        if slot
            .as_ref()
            .is_none_or(|s| s.width != width || s.height != height)
        {
            *slot = Self::new(dest, width, height);
        }
        let Some(surface) = slot else { return false };
        let stride = (width * h) as usize;
        for group in lines.chunks(BATCH) {
            let mut missing = 0u32;
            // Finish any previous BitBlt before overwriting this DIB. Combine
            // cached pixels and newly rendered rows into one native transfer.
            let pixels = surface.pixels();
            for (i, ((_, row, key), slice)) in group
                .iter()
                .zip(pixels.chunks_exact_mut(stride))
                .enumerate()
            {
                if let Some(image) = row.image.borrow().as_ref().filter(|img| img.matches(*key)) {
                    image.decode(slice);
                } else {
                    missing |= 1 << i
                }
            }
            if missing != 0 {
                for (i, (_, row, key)) in group.iter().enumerate() {
                    if missing & (1 << i) == 0 {
                        continue;
                    }
                    let y = i as i32 * h;
                    paint(
                        surface.dc,
                        RECT {
                            left: 0,
                            top: y,
                            right: width,
                            bottom: y + h,
                        },
                        row,
                        *key,
                    );
                }
            }
            if BitBlt(
                dest,
                0,
                group[0].0,
                key.width,
                group.len() as i32 * h,
                surface.dc,
                0,
                0,
                SRCCOPY,
            ) == 0
            {
                return false;
            }
            if missing != 0 {
                let pixels = surface.pixels();
                for (i, ((_, row, key), slice)) in
                    group.iter().zip(pixels.chunks_exact(stride)).enumerate()
                {
                    if missing & (1 << i) != 0 {
                        *row.image.borrow_mut() = CachedLine::encode(*key, slice);
                    }
                }
            }
        }
        true
    }

    pub(super) unsafe fn draw(
        slot: &mut Option<Self>,
        cached: &mut Option<CachedLine>,
        key: LineKey,
        dest: HDC,
        top: i32,
        paint: impl FnOnce(HDC, RECT),
    ) -> bool {
        if key.width <= 0 || key.height <= 0 {
            return false;
        }
        let width = (key.width + 3) & !3;
        let height = key.height;
        if width as usize * height as usize > MAX_LINE_PIXELS {
            return false;
        }
        if slot
            .as_ref()
            .is_none_or(|s| s.width != width || s.height != height)
        {
            *slot = Self::new(dest, width, height);
        }
        let Some(surface) = slot else { return false };
        if let Some(image) = cached.as_ref().filter(|i| i.key == key) {
            image.decode(surface.pixels());
        } else {
            paint(
                surface.dc,
                RECT {
                    right: width,
                    bottom: height,
                    ..RECT::default()
                },
            );
            *cached = CachedLine::encode(key, surface.pixels());
        }
        BitBlt(dest, 0, top, key.width, height, surface.dc, 0, 0, SRCCOPY) != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn line_cache_is_lossless_and_skips_large_images() {
        let key = LineKey {
            widths: [40; 5],
            width: 200,
            height: 200,
            icon: None,
        };
        let mut pixels = vec![0x201f1e; 200 * 200];
        for i in (0..pixels.len()).step_by(47) {
            pixels[i] = i as u32;
        }
        // Include both sides of a block boundary and the last pixel.
        pixels[31] = 0xffee2233;
        pixels[32] = 0x12345678;
        assert!(CachedLine::encode(key, &pixels[..123]).is_none());
        *pixels.last_mut().unwrap() = 0;
        let mut restored = vec![0; pixels.len()];
        let image = CachedLine::encode(key, &pixels).unwrap();
        image.decode(&mut restored);
        assert_eq!(restored, pixels);
        let mut last_pixel = vec![1; MAX_LINE_PIXELS];
        last_pixel[MAX_LINE_PIXELS - 1] = 2;
        let image = CachedLine::encode(key, &last_pixel).unwrap();
        assert_eq!(&*image.positions, &[(MAX_LINE_PIXELS / 4 - 1) as u16]);
        last_pixel.extend([3; 4]);
        assert!(CachedLine::encode(key, &last_pixel).is_none());
        for (i, p) in pixels.iter_mut().enumerate() {
            *p = i as u32;
        }
        assert!(CachedLine::encode(key, &pixels).is_none());
    }
}
