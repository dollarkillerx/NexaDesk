//! Epoch-synchronized progressive 4:4:4 lossless static-screen refinement over WebRTC.
//!
//! Video streams in browsers are 4:2:0 (chroma-subsampled), which blurs crisp colored text
//! and thin UI edges. Once the screen stays unchanged for [`REFINE_IDLE_AFTER`], this module
//! slices accumulated dirty regions from the host's full-chroma RGB surface into lossless
//! PNG tiles (`TILE_SIZE` × `TILE_SIZE`) and streams them over an ordered `"refine"`
//! DataChannel to a `<canvas id="refine">` overlay in the browser.
//!
//! Epoch synchronization prevents `IDLE_REFRESH_AFTER` video repeats from wiping the overlay:
//! only genuinely new desktop content increments `epoch`, and localized dirty rects clear
//! only the affected rectangles on the canvas so unchanged regions stay 100% lossless 4:4:4.

use std::{
    collections::{HashSet, VecDeque},
    time::Duration,
};

use nexa_media::{NativeImage, Rect};
use serde_json::json;
use tokio::sync::mpsc;

/// Binary tile header magic.
pub(crate) const REFINE_MAGIC: [u8; 4] = *b"NXRF";
/// Fixed binary header size before the PNG payload.
pub(crate) const REFINE_HEADER_LEN: usize = 24;
/// Wait after the last new frame before streaming lossless 4:4:4 tiles.
pub(crate) const REFINE_IDLE_AFTER: Duration = Duration::from_millis(150);
/// Tile edge length in stream pixels.
const TILE_SIZE: u32 = 256;
/// Maximum tiles encoded in a single idle tick so input and video never stall.
const MAX_TILES_PER_TICK: usize = 4;
/// Soft byte budget per idle tick.
const MAX_BYTES_PER_TICK: usize = 128 * 1024;
/// Upper bound on one DataChannel message (SCTP safe < 256 KiB).
const MAX_TILE_PAYLOAD: usize = 192 * 1024;
/// Collapse dirty lists larger than this into a full-frame clear/refine.
const MAX_DIRTY_RECTS: usize = 24;
/// Minimum channel slots kept free for epoch updates so tiles never starve epoch invalidation.
const RESERVED_EPOCH_SLOTS: usize = 4;

/// Messages sent from the media thread to the WebRTC loop for the `"refine"` DataChannel.
#[derive(Debug)]
pub(crate) enum RefineMsg {
    /// Text JSON control message (`{"t":"e", ...}`).
    Control(String),
    /// Binary `NXRF` tile message (24-byte header + lossless RGB24 PNG).
    Tile(Vec<u8>),
}

/// Per-stream refinement state owned by the media thread.
#[derive(Default)]
pub(crate) struct Refiner {
    epoch: u64,
    width: u32,
    height: u32,
    full_dirty: bool,
    dirty: Vec<Rect>,
    pending_tiles: VecDeque<Rect>,
    queued_for_epoch: u64,
}

impl Refiner {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Resets stream geometry (preset/display/mode change): forces a full canvas clear.
    pub(crate) fn reset(&mut self, width: u32, height: u32) -> RefineMsg {
        self.epoch = self.epoch.wrapping_add(1).max(1);
        self.width = width;
        self.height = height;
        self.full_dirty = true;
        self.dirty.clear();
        self.pending_tiles.clear();
        self.queued_for_epoch = 0;
        epoch_control_msg(self.epoch, width, height, None)
    }

    /// Records a genuinely new desktop frame (never called for `IDLE_REFRESH_AFTER` repeats).
    pub(crate) fn on_new_frame(
        &mut self,
        stream_w: u32,
        stream_h: u32,
        src_size: Option<(u32, u32)>,
        dirty: &[Rect],
    ) -> RefineMsg {
        self.epoch = self.epoch.wrapping_add(1).max(1);
        self.pending_tiles.clear();

        let size_changed = self.width != stream_w || self.height != stream_h;
        self.width = stream_w;
        self.height = stream_h;

        let mapped = map_dirty_rects(dirty, src_size, (stream_w, stream_h));
        let frame_area = u64::from(stream_w) * u64::from(stream_h);
        let dirty_area: u64 = mapped
            .iter()
            .map(|r| u64::from(r.w) * u64::from(r.h))
            .sum();

        // Clear the entire canvas when geometry changed, no damage rects were provided,
        // or the update covers most of the frame.
        let full_clear = size_changed
            || mapped.is_empty()
            || mapped.len() > MAX_DIRTY_RECTS
            || (frame_area > 0 && dirty_area * 2 >= frame_area);

        if full_clear {
            self.full_dirty = true;
            self.dirty.clear();
            epoch_control_msg(self.epoch, stream_w, stream_h, None)
        } else {
            if !self.full_dirty {
                if self.dirty.len() + mapped.len() > MAX_DIRTY_RECTS * 2 {
                    self.full_dirty = true;
                    self.dirty.clear();
                } else {
                    self.dirty.extend_from_slice(&mapped);
                }
            }
            epoch_control_msg(self.epoch, stream_w, stream_h, Some(&mapped))
        }
    }

    /// Re-announces the current epoch when the `"refine"` DataChannel opens mid-stream.
    pub(crate) fn on_resync(&mut self) -> Option<RefineMsg> {
        if self.epoch == 0 || self.width == 0 || self.height == 0 {
            return None;
        }
        self.full_dirty = true;
        self.dirty.clear();
        self.pending_tiles.clear();
        self.queued_for_epoch = 0;
        Some(epoch_control_msg(self.epoch, self.width, self.height, None))
    }

    /// True if there are tiles remaining to encode for the current static epoch.
    pub(crate) fn has_work(&self) -> bool {
        if self.epoch == 0 || self.width == 0 || self.height == 0 {
            return false;
        }
        if self.queued_for_epoch != self.epoch {
            return self.full_dirty || !self.dirty.is_empty();
        }
        !self.pending_tiles.is_empty()
    }

    /// Encodes and queues a bounded burst of lossless 4:4:4 PNG tiles while idle.
    pub(crate) fn pump_idle(
        &mut self,
        image: &NativeImage,
        out: &mpsc::Sender<RefineMsg>,
    ) -> usize {
        if self.epoch == 0 || self.width == 0 || self.height == 0 {
            return 0;
        }
        if self.queued_for_epoch != self.epoch {
            self.enqueue_tiles();
        }
        let mut sent = 0usize;
        let mut bytes = 0usize;
        while sent < MAX_TILES_PER_TICK && bytes < MAX_BYTES_PER_TICK {
            if out.capacity() <= RESERVED_EPOCH_SLOTS {
                break;
            }
            let Some(tile) = self.pending_tiles.pop_front() else {
                break;
            };
            let Some(packet) = encode_tile_packet(image, self.width, self.height, tile, self.epoch)
            else {
                // Unsupported surface or incompressible tile > limit: skip cleanly.
                continue;
            };
            let len = packet.len();
            match out.try_send(RefineMsg::Tile(packet)) {
                Ok(()) => {
                    sent += 1;
                    bytes += len;
                }
                Err(mpsc::error::TrySendError::Full(_)) => {
                    self.pending_tiles.push_front(tile);
                    break;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.pending_tiles.clear();
                    break;
                }
            }
        }
        sent
    }

    fn enqueue_tiles(&mut self) {
        self.pending_tiles.clear();
        self.queued_for_epoch = self.epoch;
        let rects: Vec<Rect> = if self.full_dirty {
            vec![Rect {
                x: 0,
                y: 0,
                w: self.width,
                h: self.height,
            }]
        } else {
            std::mem::take(&mut self.dirty)
        };
        self.full_dirty = false;
        self.dirty.clear();

        let tiles_x = self.width.div_ceil(TILE_SIZE);
        let tiles_y = self.height.div_ceil(TILE_SIZE);
        let mut seen = HashSet::new();
        let mut coords: Vec<(u32, u32)> = Vec::new();
        for r in rects {
            let x0 = r.x.min(self.width);
            let y0 = r.y.min(self.height);
            let x1 = r.x.saturating_add(r.w).min(self.width);
            let y1 = r.y.saturating_add(r.h).min(self.height);
            if x0 >= x1 || y0 >= y1 {
                continue;
            }
            let tx0 = x0 / TILE_SIZE;
            let ty0 = y0 / TILE_SIZE;
            let tx1 = (x1 - 1) / TILE_SIZE;
            let ty1 = (y1 - 1) / TILE_SIZE;
            for ty in ty0..=ty1.min(tiles_y.saturating_sub(1)) {
                for tx in tx0..=tx1.min(tiles_x.saturating_sub(1)) {
                    if seen.insert((tx, ty)) {
                        coords.push((tx, ty));
                    }
                }
            }
        }
        coords.sort_unstable_by_key(|&(tx, ty)| (ty, tx));
        for (tx, ty) in coords {
            let x = tx * TILE_SIZE;
            let y = ty * TILE_SIZE;
            let w = (self.width - x).min(TILE_SIZE);
            let h = (self.height - y).min(TILE_SIZE);
            if w > 0 && h > 0 {
                self.pending_tiles.push_back(Rect { x, y, w, h });
            }
        }
    }
}

/// Source surface pixel dimensions, when known for mapping dirty rectangles.
pub(crate) fn source_dimensions(image: &NativeImage) -> Option<(u32, u32)> {
    match image {
        #[cfg(target_os = "linux")]
        NativeImage::Bgra(b) => Some((b.width, b.height)),
        #[cfg(target_os = "linux")]
        NativeImage::Gpu(g) => Some((g.width(), g.height())),
        NativeImage::Cpu(c) => Some((c.width, c.height)),
        #[allow(unreachable_patterns)]
        _ => None,
    }
}

fn epoch_control_msg(epoch: u64, width: u32, height: u32, rects: Option<&[Rect]>) -> RefineMsg {
    let v = match rects {
        None => json!({
            "t": "e",
            "e": epoch,
            "w": width,
            "h": height,
            "clear": "all",
        }),
        Some(list) => {
            let arr: Vec<[u32; 4]> = list.iter().map(|r| [r.x, r.y, r.w, r.h]).collect();
            json!({
                "t": "e",
                "e": epoch,
                "w": width,
                "h": height,
                "r": arr,
            })
        }
    };
    RefineMsg::Control(v.to_string())
}

fn map_dirty_rects(
    dirty: &[Rect],
    src_size: Option<(u32, u32)>,
    dst_size: (u32, u32),
) -> Vec<Rect> {
    let (dw, dh) = dst_size;
    if dw == 0 || dh == 0 || dirty.is_empty() {
        return Vec::new();
    }
    let (sw, sh) = src_size.unwrap_or(dst_size);
    if sw == 0 || sh == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(dirty.len());
    for r in dirty {
        if r.w == 0 || r.h == 0 {
            continue;
        }
        let sx0 = r.x.min(sw);
        let sy0 = r.y.min(sh);
        let sx1 = r.x.saturating_add(r.w).min(sw);
        let sy1 = r.y.saturating_add(r.h).min(sh);
        if sx0 >= sx1 || sy0 >= sy1 {
            continue;
        }
        let (dx0, dy0, dx1, dy1) = if sw == dw && sh == dh {
            (sx0, sy0, sx1, sy1)
        } else {
            let x0 = ((u64::from(sx0) * u64::from(dw)) / u64::from(sw)) as u32;
            let y0 = ((u64::from(sy0) * u64::from(dh)) / u64::from(sh)) as u32;
            let x1 = ((u64::from(sx1) * u64::from(dw)).div_ceil(u64::from(sw)) as u32).min(dw);
            let y1 = ((u64::from(sy1) * u64::from(dh)).div_ceil(u64::from(sh)) as u32).min(dh);
            (x0.saturating_sub(1), y0.saturating_sub(1), (x1 + 1).min(dw), (y1 + 1).min(dh))
        };
        if dx1 > dx0 && dy1 > dy0 {
            out.push(Rect {
                x: dx0,
                y: dy0,
                w: dx1 - dx0,
                h: dy1 - dy0,
            });
        }
    }
    out
}

fn encode_tile_packet(
    image: &NativeImage,
    stream_w: u32,
    stream_h: u32,
    tile: Rect,
    epoch: u64,
) -> Option<Vec<u8>> {
    if stream_w > u32::from(u16::MAX) || stream_h > u32::from(u16::MAX) {
        return None;
    }
    let rgb = extract_tile_rgb24(image, stream_w, stream_h, tile)?;
    let mut out = Vec::with_capacity(REFINE_HEADER_LEN + (tile.w * tile.h) as usize / 2);
    out.extend_from_slice(&REFINE_MAGIC);
    out.extend_from_slice(&epoch.to_be_bytes());
    out.extend_from_slice(&(tile.x as u16).to_be_bytes());
    out.extend_from_slice(&(tile.y as u16).to_be_bytes());
    out.extend_from_slice(&(tile.w as u16).to_be_bytes());
    out.extend_from_slice(&(tile.h as u16).to_be_bytes());
    out.extend_from_slice(&(stream_w as u16).to_be_bytes());
    out.extend_from_slice(&(stream_h as u16).to_be_bytes());
    debug_assert_eq!(out.len(), REFINE_HEADER_LEN);

    let mut encoder = png::Encoder::new(&mut out, tile.w, tile.h);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(&rgb).ok()?;
    writer.finish().ok()?;

    if out.len() > MAX_TILE_PAYLOAD {
        return None;
    }
    Some(out)
}

#[cfg(target_os = "linux")]
fn extract_bgra_tile_rgb24(
    bgra: &nexa_media::frame::BgraFrame,
    stream_w: u32,
    stream_h: u32,
    tile: Rect,
) -> Option<Vec<u8>> {
    if bgra.width == 0 || bgra.height == 0 || tile.w == 0 || tile.h == 0 {
        return None;
    }
    let stride = bgra.stride as usize;
    if bgra.data.len() < (bgra.height as usize).saturating_mul(stride) {
        return None;
    }
    let mut rgb = vec![0u8; (tile.w as usize) * (tile.h as usize) * 3];
    if bgra.width == stream_w && bgra.height == stream_h {
        // Fast 1:1 pixel-exact BGRA -> RGB24 copy (true lossless 4:4:4).
        for row in 0..tile.h as usize {
            let sy = (tile.y as usize) + row;
            let src_row = &bgra.data[sy * stride..];
            let dst_row = &mut rgb[row * (tile.w as usize) * 3..];
            for col in 0..tile.w as usize {
                let s = ((tile.x as usize) + col) * 4;
                let d = col * 3;
                dst_row[d] = src_row[s + 2];
                dst_row[d + 1] = src_row[s + 1];
                dst_row[d + 2] = src_row[s];
            }
        }
    } else {
        // Scaled stream: nearest/box-sampled RGB24 (full 4:4:4 chroma at stream resolution).
        let sw = bgra.width as usize;
        let sh = bgra.height as usize;
        let dw = stream_w as usize;
        let dh = stream_h as usize;
        for row in 0..tile.h as usize {
            let dy = (tile.y as usize) + row;
            let sy = ((dy * sh) / dh).min(sh - 1);
            let src_row = &bgra.data[sy * stride..];
            let dst_row = &mut rgb[row * (tile.w as usize) * 3..];
            for col in 0..tile.w as usize {
                let dx = (tile.x as usize) + col;
                let sx = ((dx * sw) / dw).min(sw - 1);
                let s = sx * 4;
                let d = col * 3;
                dst_row[d] = src_row[s + 2];
                dst_row[d + 1] = src_row[s + 1];
                dst_row[d + 2] = src_row[s];
            }
        }
    }
    Some(rgb)
}

fn extract_tile_rgb24(
    image: &NativeImage,
    _stream_w: u32,
    _stream_h: u32,
    _tile: Rect,
) -> Option<Vec<u8>> {
    match image {
        #[cfg(target_os = "linux")]
        NativeImage::Bgra(bgra) => extract_bgra_tile_rgb24(bgra, _stream_w, _stream_h, _tile),
        #[cfg(target_os = "linux")]
        NativeImage::Gpu(gpu) => {
            // 1-shot idle D->H readback from owned GPU surface (only after 150 ms idle).
            let bgra = gpu.readback_bgra().ok()?;
            extract_bgra_tile_rgb24(&bgra, _stream_w, _stream_h, _tile)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_advances_only_on_new_frames_and_clears_localized_dirty_rects() {
        let mut r = Refiner::new();
        let m1 = r.on_new_frame(1920, 1080, Some((1920, 1080)), &[]);
        assert_eq!(r.epoch(), 1);
        let RefineMsg::Control(txt1) = m1 else { panic!("expected control") };
        let v1: serde_json::Value = serde_json::from_str(&txt1).unwrap();
        assert_eq!(v1["t"], "e");
        assert_eq!(v1["e"], 1);
        assert_eq!(v1["clear"], "all");

        // Localized blinking cursor damage should clear only that rect, not "all".
        let cursor_rect = Rect {
            x: 100,
            y: 200,
            w: 12,
            h: 24,
        };
        let m2 = r.on_new_frame(1920, 1080, Some((1920, 1080)), &[cursor_rect]);
        assert_eq!(r.epoch(), 2);
        let RefineMsg::Control(txt2) = m2 else { panic!("expected control") };
        let v2: serde_json::Value = serde_json::from_str(&txt2).unwrap();
        assert_eq!(v2["e"], 2);
        assert!(v2.get("clear").is_none());
        assert_eq!(v2["r"], serde_json::json!([[100, 200, 12, 24]]));

        // Resync forces full clear for the same epoch.
        let m3 = r.on_resync().unwrap();
        let RefineMsg::Control(txt3) = m3 else { panic!("expected control") };
        let v3: serde_json::Value = serde_json::from_str(&txt3).unwrap();
        assert_eq!(v3["e"], 2);
        assert_eq!(v3["clear"], "all");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn encodes_pixel_exact_444_lossless_png_tiles_from_bgra() {
        use std::sync::Arc;
        let w = 300u32;
        let h = 260u32;
        let stride = w * 4;
        let mut data = vec![0u8; (stride * h) as usize];
        // Paint a sharp 1-px red/blue checkerboard (worst case for 4:2:0 subsampling).
        for y in 0..h {
            for x in 0..w {
                let off = (y * stride + x * 4) as usize;
                if (x + y) % 2 == 0 {
                    // BGRA: pure red (R=255, G=0, B=0)
                    data[off] = 0;
                    data[off + 1] = 0;
                    data[off + 2] = 255;
                    data[off + 3] = 255;
                } else {
                    // BGRA: pure blue (R=0, G=0, B=255)
                    data[off] = 255;
                    data[off + 1] = 0;
                    data[off + 2] = 0;
                    data[off + 3] = 255;
                }
            }
        }
        let img = NativeImage::Bgra(Arc::new(nexa_media::frame::BgraFrame::from_vec(
            w,
            h,
            stride,
            1,
            data,
        )));
        let mut refiner = Refiner::new();
        let _ = refiner.on_new_frame(w, h, Some((w, h)), &[]);
        let (tx, mut rx) = mpsc::channel(16);
        let sent = refiner.pump_idle(&img, &tx);
        // 300x260 with 256x256 tiles = 2x2 = 4 tiles, all fit in one tick.
        assert_eq!(sent, 4);
        assert!(!refiner.has_work());

        let mut covered = 0u32;
        while let Ok(RefineMsg::Tile(pkt)) = rx.try_recv() {
            assert_eq!(&pkt[0..4], &REFINE_MAGIC);
            let epoch = u64::from_be_bytes(pkt[4..12].try_into().unwrap());
            let tx_x = u16::from_be_bytes(pkt[12..14].try_into().unwrap()) as u32;
            let tx_y = u16::from_be_bytes(pkt[14..16].try_into().unwrap()) as u32;
            let tw = u16::from_be_bytes(pkt[16..18].try_into().unwrap()) as u32;
            let th = u16::from_be_bytes(pkt[18..20].try_into().unwrap()) as u32;
            let fw = u16::from_be_bytes(pkt[20..22].try_into().unwrap()) as u32;
            let fh = u16::from_be_bytes(pkt[22..24].try_into().unwrap()) as u32;
            assert_eq!(epoch, 1);
            assert_eq!((fw, fh), (w, h));
            covered += tw * th;

            // Decode PNG and assert 0 pixel error (100% lossless 4:4:4).
            let decoder = png::Decoder::new(std::io::Cursor::new(&pkt[REFINE_HEADER_LEN..]));
            let mut reader = decoder.read_info().unwrap();
            let mut decoded = vec![0u8; reader.output_buffer_size().unwrap()];
            let info = reader.next_frame(&mut decoded).unwrap();
            assert_eq!((info.width, info.height), (tw, th));
            assert_eq!(info.color_type, png::ColorType::Rgb);
            for ry in 0..th {
                for rx_col in 0..tw {
                    let gx = tx_x + rx_col;
                    let gy = tx_y + ry;
                    let idx = ((ry * tw + rx_col) * 3) as usize;
                    let px = &decoded[idx..idx + 3];
                    if (gx + gy).is_multiple_of(2) {
                        assert_eq!(px, &[255, 0, 0]);
                    } else {
                        assert_eq!(px, &[0, 0, 255]);
                    }
                }
            }
        }
        assert_eq!(covered, w * h);
    }
}
