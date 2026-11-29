use alloc::string::String;
use alloc::vec::Vec;
use core::mem::align_of;
use core::ptr::copy_nonoverlapping;

use sbm_gfx::{Framebuffer, Rgba};
use uefi::proto::console::gop::{
    BltOp, BltPixel, BltRegion, GraphicsOutput, Mode, PixelBitmask, PixelFormat,
};
use uefi::proto::console::pointer::{AbsolutePointer, Pointer};
use uefi::{boot, proto::console::gop::FrameBuffer as GopFrame};

use crate::firmware::{mark, open_shared};

pub struct Screen {
    gop: uefi::boot::ScopedProtocol<GraphicsOutput>,
    format: PixelFormat,
    mask: Option<PixelBitmask>,
    stride: usize,
    width: u32,
    height: u32,
    /// Shadow copy of the last presented framebuffer in cached RAM so we can
    /// diff and transmit only tight dirty rectangles to the GPU.
    prev_px: Vec<u32>,
    has_prev: bool,
    /// Reusable scratch buffer for `GOP.Blt(BufferToVideo)` transfers.
    blt_buf: Vec<BltPixel>,
}

impl Screen {
    pub fn open() -> Option<Self> {
        let handles = boot::find_handles::<GraphicsOutput>().ok()?;
        let mut fallback = None;
        for handle in handles {
            let Ok(mut gop) = open_shared::<GraphicsOutput>(handle) else {
                continue;
            };
            choose_mode(&mut gop);
            let info = gop.current_mode_info();
            let (width, height) = info.resolution();
            let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
                continue;
            };
            if width == 0 || height == 0 {
                continue;
            }
            let screen = Self {
                format: info.pixel_format(),
                mask: info.pixel_bitmask(),
                stride: info.stride().max(width as usize),
                width,
                height,
                gop,
                prev_px: Vec::new(),
                has_prev: false,
                blt_buf: Vec::new(),
            };
            if width >= 640 && height >= 480 {
                return Some(screen);
            }
            fallback = Some(screen);
        }
        fallback
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn describe(&self) -> String {
        alloc::format!(
            "{}x{} {:?} stride={}",
            self.width,
            self.height,
            self.format,
            self.stride
        )
    }

    /// Present `fb` using cached-RAM dirty-band diffing + `GOP.Blt` so
    /// bare-metal UEFI displays update at 60+ FPS instead of stalling on
    /// millions of uncached per-pixel MMIO writes.
    pub fn present(&mut self, fb: &Framebuffer) -> bool {
        let width = self.width as usize;
        let height = self.height as usize;
        let pixels = width.saturating_mul(height);
        if fb.px.len() < pixels || width == 0 || height == 0 {
            return false;
        }
        let fb_w = fb.width as usize;
        if fb_w < width {
            return false;
        }

        if !self.has_prev || self.prev_px.len() != pixels {
            self.prev_px.resize(pixels, 0);
            if fb_w == width {
                self.prev_px.copy_from_slice(&fb.px[..pixels]);
            } else {
                for y in 0..height {
                    let src = &fb.px[y * fb_w..y * fb_w + width];
                    self.prev_px[y * width..(y + 1) * width].copy_from_slice(src);
                }
            }
            self.has_prev = self.blit_rect(fb, 0, 0, width, height);
            return self.has_prev;
        }

        // Scan rows in cached RAM and flush contiguous dirty horizontal bands.
        let mut presented = true;
        let mut band_active = false;
        let mut band_y0 = 0usize;
        let mut band_y1 = 0usize;
        let mut band_x0 = width;
        let mut band_x1 = 0usize;

        for y in 0..height {
            let src_row = &fb.px[y * fb_w..y * fb_w + width];
            let prev_row = &mut self.prev_px[y * width..(y + 1) * width];
            if src_row == prev_row {
                if band_active {
                    presented &=
                        self.blit_rect(fb, band_x0, band_y0, band_x1 - band_x0, band_y1 - band_y0);
                    band_active = false;
                }
                continue;
            }
            // Find exact differing horizontal span on this row.
            let mut row_x0 = 0usize;
            while row_x0 < width && src_row[row_x0] == prev_row[row_x0] {
                row_x0 += 1;
            }
            let mut row_x1 = width;
            while row_x1 > row_x0 && src_row[row_x1 - 1] == prev_row[row_x1 - 1] {
                row_x1 -= 1;
            }
            prev_row[row_x0..row_x1].copy_from_slice(&src_row[row_x0..row_x1]);

            if !band_active {
                band_active = true;
                band_y0 = y;
                band_y1 = y + 1;
                band_x0 = row_x0;
                band_x1 = row_x1;
            } else {
                band_y1 = y + 1;
                band_x0 = band_x0.min(row_x0);
                band_x1 = band_x1.max(row_x1);
                if band_y1 - band_y0 >= 128 {
                    presented &=
                        self.blit_rect(fb, band_x0, band_y0, band_x1 - band_x0, band_y1 - band_y0);
                    band_active = false;
                }
            }
        }

        if band_active {
            presented &= self.blit_rect(fb, band_x0, band_y0, band_x1 - band_x0, band_y1 - band_y0);
        }
        if !presented {
            self.has_prev = false;
        }
        presented
    }

    /// Blit an exact rectangle `(x, y, w, h)` from `fb` to the display,
    /// preferring firmware-accelerated `GOP.Blt(BufferToVideo)` with a
    /// row-wise bulk MMIO fallback.
    fn blit_rect(&mut self, fb: &Framebuffer, x: usize, y: usize, w: usize, h: usize) -> bool {
        if w == 0 || h == 0 {
            return true;
        }
        let fb_w = fb.width as usize;
        let count = w.saturating_mul(h);
        self.blt_buf.clear();
        if self.blt_buf.capacity() < count {
            self.blt_buf.reserve(count - self.blt_buf.len());
        }
        for row in y..y + h {
            let start = row * fb_w + x;
            for &pixel in &fb.px[start..start + w] {
                let color = Rgba(pixel);
                self.blt_buf
                    .push(BltPixel::new(color.r(), color.g(), color.b()));
            }
        }
        if self
            .gop
            .blt(BltOp::BufferToVideo {
                buffer: &self.blt_buf,
                src: BltRegion::Full,
                dest: (x, y),
                dims: (w, h),
            })
            .is_ok()
        {
            return true;
        }

        if self.format == PixelFormat::BltOnly {
            return false;
        }
        self.blit_rect_mmio(fb, x, y, w, h)
    }

    fn blit_rect_mmio(&mut self, fb: &Framebuffer, x: usize, y: usize, w: usize, h: usize) -> bool {
        let format = self.format;
        let mask = self.mask;
        let stride = self.stride;
        let fb_w = fb.width as usize;
        let mut frame = self.gop.frame_buffer();
        let required_bytes = (y + h)
            .saturating_sub(1)
            .saturating_mul(stride)
            .saturating_add(x + w)
            .saturating_mul(4);
        if frame.as_mut_ptr().is_null() || frame.size() < required_bytes {
            return false;
        }
        let base_ptr = frame.as_mut_ptr();
        let aligned = (base_ptr as usize).is_multiple_of(align_of::<u32>());
        if format == PixelFormat::Bgr && aligned {
            // Bulk row copy (much faster than per-pixel volatile writes).
            for row in y..y + h {
                let src = &fb.px[row * fb_w + x..row * fb_w + x + w];
                let dst_offset = (row * stride + x) * 4;
                unsafe {
                    copy_nonoverlapping(src.as_ptr().cast::<u8>(), base_ptr.add(dst_offset), w * 4);
                }
            }
            return true;
        }
        for row in y..y + h {
            for col in x..x + w {
                let source = fb.px[row * fb_w + col];
                let packed = pack_pixel(source, format, mask);
                let index = (row * stride + col) * 4;
                write_pixel(&mut frame, index, packed, aligned);
            }
        }
        true
    }
}

pub struct Mouse {
    relative: Vec<uefi::boot::ScopedProtocol<Pointer>>,
    absolute: Vec<uefi::boot::ScopedProtocol<AbsolutePointer>>,
    x: i32,
    y: i32,
    frac_x: i64,
    frac_y: i64,
    left_down: bool,
    /// Becomes true only once a pointer handle actually delivers movement or
    /// button input, so dummy/unconnected firmware pointer handles never leave
    /// a frozen cursor stuck on screen.
    active: bool,
}

pub struct PointerSample {
    pub x: u32,
    pub y: u32,
    pub moved: bool,
    pub clicked: bool,
    pub active: bool,
}

impl Mouse {
    pub fn open(width: u32, height: u32) -> Self {
        let mut relative: Vec<uefi::boot::ScopedProtocol<Pointer>> =
            boot::find_handles::<Pointer>()
                .ok()
                .map(|handles| {
                    handles
                        .into_iter()
                        .filter_map(|handle| open_shared::<Pointer>(handle).ok())
                        .collect()
                })
                .unwrap_or_default();
        let mut absolute: Vec<uefi::boot::ScopedProtocol<AbsolutePointer>> =
            boot::find_handles::<AbsolutePointer>()
                .ok()
                .map(|handles| {
                    handles
                        .into_iter()
                        .filter_map(|handle| open_shared::<AbsolutePointer>(handle).ok())
                        .collect()
                })
                .unwrap_or_default();
        for pointer in &mut relative {
            let _ = pointer.reset(false);
        }
        for pointer in &mut absolute {
            let _ = pointer.reset(false);
        }
        mark(&alloc::format!(
            "pointer relative={} absolute={}",
            relative.len(),
            absolute.len()
        ));
        Self {
            relative,
            absolute,
            x: i32::try_from(width / 2).unwrap_or(0),
            y: i32::try_from(height / 2).unwrap_or(0),
            frac_x: 0,
            frac_y: 0,
            left_down: false,
            active: false,
        }
    }

    pub fn poll(&mut self, width: u32, height: u32) -> PointerSample {
        let mut moved = false;
        let mut saw_button = false;
        let mut down = false;
        let mut dx = 0i32;
        let mut dy = 0i32;
        for pointer in &mut self.relative {
            let resolution_x = pointer.mode().resolution_x;
            let resolution_y = pointer.mode().resolution_y;
            // Drain up to 8 buffered packets per poll so fast touchpad swipes
            // stay responsive without queuing lag behind the UI loop.
            for _ in 0..8 {
                let Ok(Some(state)) = pointer.read_state() else {
                    break;
                };
                dx = dx.saturating_add(scale_accum(
                    state.relative_movement_x,
                    resolution_x,
                    &mut self.frac_x,
                ));
                dy = dy.saturating_add(scale_accum(
                    state.relative_movement_y,
                    resolution_y,
                    &mut self.frac_y,
                ));
                if state.relative_movement_x != 0
                    || state.relative_movement_y != 0
                    || bool::from(state.left_button)
                    || self.left_down
                {
                    saw_button = true;
                    down |= bool::from(state.left_button);
                }
            }
        }
        if dx != 0 || dy != 0 {
            let max_x = i32::try_from(width.saturating_sub(1)).unwrap_or(0);
            let max_y = i32::try_from(height.saturating_sub(1)).unwrap_or(0);
            self.x = (self.x + dx).clamp(0, max_x);
            self.y = (self.y + dy).clamp(0, max_y);
            moved = true;
            self.active = true;
        }
        let mut absolute_x = None;
        let mut absolute_y = None;
        let mut absolute_down = false;
        for pointer in &mut self.absolute {
            let mode = *pointer.mode();
            if let Ok(Some(state)) = pointer.read_state()
                && mode.absolute_max_x > mode.absolute_min_x
                && mode.absolute_max_y > mode.absolute_min_y
            {
                let mapped_x = map_range(
                    state.current_x,
                    mode.absolute_min_x,
                    mode.absolute_max_x,
                    width,
                );
                let mapped_y = map_range(
                    state.current_y,
                    mode.absolute_min_y,
                    mode.absolute_max_y,
                    height,
                );
                let btn = state.active_buttons & 1 != 0;
                // Ignore initial (0,0) untouched frames from idle touchscreens
                // until the pointer moves or presses.
                if state.current_x != 0 || state.current_y != 0 || btn || self.active {
                    absolute_x = Some(mapped_x);
                    absolute_y = Some(mapped_y);
                    absolute_down |= btn;
                    saw_button = true;
                }
            }
        }
        if let (Some(x), Some(y)) = (absolute_x, absolute_y) {
            let next_x = i32::try_from(x).unwrap_or(self.x);
            let next_y = i32::try_from(y).unwrap_or(self.y);
            if next_x != self.x || next_y != self.y {
                moved = true;
                self.active = true;
            }
            self.x = next_x;
            self.y = next_y;
            down |= absolute_down;
        }
        if saw_button && down {
            self.active = true;
        }
        let clicked = saw_button && down && !self.left_down;
        if saw_button {
            self.left_down = down;
        }
        PointerSample {
            x: u32::try_from(self.x.max(0)).unwrap_or(0),
            y: u32::try_from(self.y.max(0)).unwrap_or(0),
            moved,
            clicked,
            active: self.active,
        }
    }
}

fn choose_mode(gop: &mut GraphicsOutput) {
    let current = gop.current_mode_info();
    let (width, height) = current.resolution();
    if (1024..=2560).contains(&width) && (768..=1600).contains(&height) {
        return;
    }
    let mut best: Option<Mode> = None;
    let mut best_score = 0usize;
    for mode in gop.modes() {
        let (mode_width, mode_height) = mode.info().resolution();
        let score = if (800..=2560).contains(&mode_width) && (600..=1600).contains(&mode_height) {
            mode_width.saturating_mul(mode_height)
        } else {
            0
        };
        if score > best_score {
            best_score = score;
            best = Some(mode);
        }
    }
    if let Some(mode) = best.as_ref() {
        let _ = gop.set_mode(mode);
    }
}

fn pack_pixel(pixel: u32, format: PixelFormat, mask: Option<PixelBitmask>) -> u32 {
    match format {
        PixelFormat::Bgr => pixel,
        PixelFormat::Rgb => {
            let red = (pixel >> 16) & 0xff;
            let green = (pixel >> 8) & 0xff;
            let blue = pixel & 0xff;
            (blue << 16) | (green << 8) | red
        }
        PixelFormat::Bitmask => mask.map(|mask| pack_mask(pixel, mask)).unwrap_or(pixel),
        PixelFormat::BltOnly => pixel,
    }
}

fn pack_mask(pixel: u32, mask: PixelBitmask) -> u32 {
    let red = ((pixel >> 16) & 0xff) as u8;
    let green = ((pixel >> 8) & 0xff) as u8;
    let blue = pixel as u8;
    channel(mask.red, red) | channel(mask.green, green) | channel(mask.blue, blue)
}

fn channel(mask: u32, value: u8) -> u32 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let width = mask.count_ones();
    if width == 0 || width >= 31 {
        return 0;
    }
    let max = (1u32 << width) - 1;
    ((u32::from(value) * max) / 255) << shift
}

fn write_pixel(frame: &mut GopFrame<'_>, index: usize, value: u32, aligned: bool) {
    if index.saturating_add(4) > frame.size() {
        return;
    }
    unsafe {
        if aligned {
            frame.write_value(index, value);
        } else {
            for (offset, byte) in value.to_le_bytes().into_iter().enumerate() {
                frame.write_byte(index + offset, byte);
            }
        }
    }
}

/// Scales raw UEFI `SimplePointer` deltas using a persistent sub-pixel
/// remainder so high-DPI touchpads (large `resolution` values) never truncate
/// gentle finger motion down to zero.
fn scale_accum(raw: i32, resolution: u64, frac: &mut i64) -> i32 {
    if raw == 0 {
        return 0;
    }
    let res = i64::try_from(resolution).unwrap_or(0);
    if res <= 1 {
        return raw.clamp(-64, 64);
    }
    // 1 "unit" of movement (~1/24 inch or ~1 mm depending on firmware) maps to
    // ~24 px, keeping remainder across polls so tiny deltas accumulate smoothly.
    let total = frac.saturating_add(i64::from(raw).saturating_mul(24));
    let step = total / res;
    *frac = total % res;
    let step_i32 = i32::try_from(step).unwrap_or(0);
    step_i32.clamp(-64, 64)
}

fn map_range(value: u64, min: u64, max: u64, span: u32) -> u32 {
    if span == 0 || max <= min {
        return 0;
    }
    let value = value.clamp(min, max) - min;
    let span = u128::from(span.saturating_sub(1));
    u32::try_from(u128::from(value) * span / u128::from(max - min)).unwrap_or(0)
}
