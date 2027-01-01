//! Mixed-codec EGFX frames: lossless ClearCodec tiles beside H.264.
//!
//! **Execution path:** EGFX, both products (desktop pipeline now; the QEMU
//! console to follow). **Status:** Active behind `[egfx.multicodec] enabled`,
//! default off.
//!
//! H.264 smears text and flat UI; ClearCodec reproduces it exactly and is
//! cheap for it, but costly for photos and motion. A frame may carry both
//! (MS-RDPEGFX 2.2.3.7 guarantees AVC420 beside other codecs from capability
//! version 10.4): H.264 is painted only inside its region rectangles, and the
//! lossless tiles are painted after it, so each tile shows whichever codec
//! owns it.
//!
//! The router works on a grid of 64x64 tiles and keeps, per tile, a
//! fingerprint of what the client was last sent. That, not compositor damage,
//! decides what is stale, so a compositor that over- or under-reports damage
//! cannot leave stale pixels on the client. Routing, per the Phase 1 design
//! (lamco-admin `MULTICODEC-PHASE1-DESIGN-2026-09-24.md` section 3.2):
//! - a large change (window switch, scroll of most of the screen) goes out
//!   as H.264 at once;
//! - a tile that keeps changing for `h264_enter_ms` moves to H.264 and stays
//!   there until it has been quiet for `h264_leave_ms`;
//! - any other change goes lossless, unless its ClearCodec encoding is larger
//!   than `lossless_tile_max_bytes` (photo-like content), which goes H.264;
//! - an H.264 tile that has settled is refreshed to lossless, oldest first,
//!   within a `refresh_kbps` byte budget and only while the client keeps up.
//!
//! One encoder picture covers the whole surface every time H.264 is sent, so
//! the encoder and the client decoder stay in step whichever tiles are shown;
//! a frame with nothing for H.264 skips the encoder entirely.

pub mod stream;

use std::time::{Duration, Instant};

use ironrdp_graphics::clearcodec::ClearCodecEncoder;
use serde::{Deserialize, Serialize};
use tracing::debug;

pub const TILE: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MulticodecConfig {
    /// Send mixed frames to clients that can decode them (EGFX 10.4+ with
    /// AVC420). Off: every frame is a full-surface H.264 picture.
    pub enabled: bool,
    /// How long a tile must keep changing before it moves to H.264.
    pub h264_enter_ms: u32,
    /// How long an H.264 tile must stay unchanged before it may go lossless.
    pub h264_leave_ms: u32,
    /// Share of tiles changing in one frame (percent) above which the whole
    /// change goes out as H.264.
    pub large_change_percent: u8,
    /// A changed tile whose ClearCodec encoding is larger than this goes to
    /// H.264 instead (photos, gradients).
    pub lossless_tile_max_bytes: u32,
    /// Bandwidth for refreshing settled H.264 tiles to lossless.
    pub refresh_kbps: u32,
    /// Minimum quiet time before a settled H.264 tile is refreshed; the
    /// router also waits at least two round trips.
    pub settle_ms: u32,
}

impl Default for MulticodecConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            h264_enter_ms: 500,
            h264_leave_ms: 1000,
            large_change_percent: 25,
            lossless_tile_max_bytes: 6144,
            refresh_kbps: 2000,
            settle_ms: 200,
        }
    }
}

impl MulticodecConfig {
    /// Values outside these ranges make the router misbehave (a zero enter
    /// time sends every tile to H.264, a zero budget never refreshes).
    pub fn validate(&self) -> Result<(), String> {
        let checks = [
            (self.h264_enter_ms, 50, 10_000, "h264_enter_ms"),
            (self.h264_leave_ms, 100, 60_000, "h264_leave_ms"),
            (
                u32::from(self.large_change_percent),
                1,
                100,
                "large_change_percent",
            ),
            (
                self.lossless_tile_max_bytes,
                512,
                65_536,
                "lossless_tile_max_bytes",
            ),
            (self.refresh_kbps, 100, 100_000, "refresh_kbps"),
            (self.settle_ms, 50, 10_000, "settle_ms"),
        ];
        for (value, min, max, name) in checks {
            if !(min..=max).contains(&value) {
                return Err(format!(
                    "egfx.multicodec.{name} = {value} is outside {min}..={max}"
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileRect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

/// One tile's lossless update.
pub struct LosslessTile {
    pub rect: TileRect,
    pub clearcodec: Vec<u8>,
    /// Sent to replace a settled H.264 tile, rather than for a change.
    pub refresh: bool,
}

/// What to send for one frame.
#[derive(Default)]
pub struct FramePlan {
    /// When non-empty, encode the whole frame with H.264 and paint it only
    /// inside these rectangles (disjoint, row-merged tiles).
    pub h264_regions: Vec<TileRect>,
    pub lossless: Vec<LosslessTile>,
    h264_tiles: Vec<usize>,
    fingerprints: Vec<u64>,
}

impl FramePlan {
    pub fn is_empty(&self) -> bool {
        self.h264_regions.is_empty() && self.lossless.is_empty()
    }

    pub fn lossless_bytes(&self) -> usize {
        self.lossless.iter().map(|t| t.clearcodec.len()).sum()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Owner {
    Unsent,
    H264,
    Lossless,
}

#[derive(Debug, Clone)]
struct TileState {
    owner: Owner,
    /// Fingerprint of the pixels the client last received for this tile.
    sent: Option<u64>,
    /// Fingerprint in the previous frame, for change activity.
    previous: Option<u64>,
    /// The current pixels exceeded the lossless size limit.
    costly: bool,
    last_change: Option<Instant>,
    /// Start of the current run of changes (reset after a gap).
    active_since: Option<Instant>,
    /// When the client started holding lossy (H.264) pixels for this tile.
    lossy_since: Option<Instant>,
}

impl TileState {
    fn new() -> Self {
        Self {
            owner: Owner::Unsent,
            sent: None,
            previous: None,
            costly: false,
            last_change: None,
            active_since: None,
            lossy_since: None,
        }
    }
}

/// Counters for the heartbeat log and telemetry.
#[derive(Debug, Default, Clone)]
pub struct MulticodecStats {
    pub frames: u64,
    pub h264_frames: u64,
    pub h264_tiles: u64,
    pub lossless_tiles: u64,
    pub lossless_bytes: u64,
    pub refresh_tiles: u64,
    pub refresh_bytes: u64,
}

pub struct MulticodecEngine {
    config: MulticodecConfig,
    width: usize,
    height: usize,
    columns: usize,
    tiles: Vec<TileState>,
    /// Encodes what is sent. Every call advances the ClearCodec sequence
    /// number the client checks (FreeRDP rejects a gap and never resyncs),
    /// so its output is never discarded.
    clearcodec: ClearCodecEncoder,
    /// Measures what a tile would cost; its output never reaches the wire.
    probe: ClearCodecEncoder,
    refresh_batch_bytes: f64,
    refresh_tokens: f64,
    refreshed_at: Option<Instant>,
    stats: MulticodecStats,
}

/// A gap in changes this long ends a tile's activity run.
const ACTIVITY_GAP: Duration = Duration::from_millis(300);

impl MulticodecEngine {
    /// `width` and `height` are the surface (display) size.
    pub fn new(config: MulticodecConfig, width: u16, height: u16) -> Self {
        let (width, height) = (usize::from(width), usize::from(height));
        let columns = width.div_ceil(TILE);
        let rows = height.div_ceil(TILE);
        Self {
            config,
            width,
            height,
            columns,
            tiles: vec![TileState::new(); columns * rows],
            clearcodec: ClearCodecEncoder::new(),
            probe: ClearCodecEncoder::new(),
            refresh_batch_bytes: f64::INFINITY,
            refresh_tokens: 0.0,
            refreshed_at: None,
            stats: MulticodecStats::default(),
        }
    }

    /// Forget what the client holds (new surface, decoder reset): the next
    /// frame sends everything.
    pub fn reset(&mut self) {
        self.tiles.fill(TileState::new());
    }

    /// The surface size the engine was built for.
    pub fn size(&self) -> (u16, u16) {
        (self.width as u16, self.height as u16)
    }

    pub fn stats(&self) -> &MulticodecStats {
        &self.stats
    }

    /// Keep a burst of background tiles from delaying the next input response.
    /// At low frame rates allow at least one interval's worth of credit so a
    /// static desktop can still use the configured refresh rate.
    pub fn set_refresh_fps(&mut self, fps: u32) {
        let per_frame = self.refresh_bytes_per_second() / f64::from(fps.max(1));
        self.refresh_batch_bytes = per_frame.max(64.0 * 1024.0);
    }

    /// Whether a settled H.264 tile is waiting for its lossless refresh, so
    /// the pipeline should run a frame even with no new damage.
    pub fn refresh_due(&self, now: Instant, rtt: Duration) -> bool {
        let settle = self.settle_time(rtt);
        self.tiles.iter().any(|t| {
            t.owner == Owner::H264
                && t.last_change
                    .is_none_or(|at| now.duration_since(at) >= settle)
        })
    }

    fn settle_time(&self, rtt: Duration) -> Duration {
        Duration::from_millis(u64::from(self.config.settle_ms)).max(rtt * 2)
    }

    fn tile_rect(&self, index: usize) -> TileRect {
        let (column, row) = (index % self.columns, index / self.columns);
        let x = column * TILE;
        let y = row * TILE;
        TileRect {
            x: x as u16,
            y: y as u16,
            width: TILE.min(self.width - x) as u16,
            height: TILE.min(self.height - y) as u16,
        }
    }

    /// Decide what to send for `frame` (BGRx, `stride` bytes per row, at
    /// least the surface size). `client_backlogged` holds refreshes back.
    pub fn plan(
        &mut self,
        frame: &[u8],
        stride: usize,
        now: Instant,
        rtt: Duration,
        client_backlogged: bool,
    ) -> FramePlan {
        let fingerprints: Vec<u64> = (0..self.tiles.len())
            .map(|i| fingerprint(frame, stride, self.tile_rect(i)))
            .collect();

        // Activity: did the tile change since the previous frame?
        let mut changed_now = 0usize;
        for (tile, &fp) in self.tiles.iter_mut().zip(&fingerprints) {
            if tile.previous != Some(fp) {
                changed_now += 1;
                let run_continues = tile
                    .last_change
                    .is_some_and(|at| now.duration_since(at) < ACTIVITY_GAP);
                if !run_continues {
                    tile.active_since = Some(now);
                }
                tile.last_change = Some(now);
                tile.previous = Some(fp);
                tile.costly = false;
            }
        }
        let large = changed_now * 100
            >= self.tiles.len() * usize::from(self.config.large_change_percent).max(1);

        let enter = Duration::from_millis(u64::from(self.config.h264_enter_ms));
        let leave = Duration::from_millis(u64::from(self.config.h264_leave_ms));
        let mut h264_tiles: Vec<usize> = Vec::new();
        let mut lossless: Vec<LosslessTile> = Vec::new();

        for (index, &fp) in fingerprints.iter().enumerate() {
            let tile = &self.tiles[index];
            if tile.sent == Some(fp) {
                continue;
            }
            let continuous = tile
                .active_since
                .is_some_and(|since| now.duration_since(since) >= enter);
            let recently_h264 = tile.owner == Owner::H264
                && tile
                    .last_change
                    .is_some_and(|at| now.duration_since(at) < leave);
            if large || continuous || recently_h264 {
                h264_tiles.push(index);
                continue;
            }
            if self.costly(index, frame, stride) {
                h264_tiles.push(index);
            } else {
                let rect = self.tile_rect(index);
                lossless.push(LosslessTile {
                    rect,
                    clearcodec: self.encode_lossless(frame, stride, rect),
                    refresh: false,
                });
            }
        }

        // Settled H.264 tiles go lossless within the refresh budget.
        if !client_backlogged {
            self.refill_refresh_tokens(now);
            // Keep unused credit for the next batch. Charge the last tile in
            // full even when it crosses the limit.
            let reserve = (self.refresh_tokens - self.refresh_batch_bytes).max(0.0);
            let settle = self.settle_time(rtt);
            let mut settled: Vec<usize> = (0..self.tiles.len())
                .filter(|&i| {
                    let tile = &self.tiles[i];
                    tile.owner == Owner::H264
                        && tile.sent == Some(fingerprints[i])
                        && tile
                            .last_change
                            .is_none_or(|at| now.duration_since(at) >= settle)
                })
                .collect();
            settled.sort_by_key(|&i| self.tiles[i].lossy_since);
            // Text and UI first; photo-like tiles only once none of those is
            // waiting, as they cost many times more for the same area.
            let mut costly = Vec::new();
            let mut cheap_left = false;
            for index in settled {
                if self.costly(index, frame, stride) {
                    costly.push(index);
                    continue;
                }
                if self.refresh_tokens <= reserve {
                    cheap_left = true;
                    break;
                }
                let rect = self.tile_rect(index);
                let data = self.encode_lossless(frame, stride, rect);
                self.refresh_tokens -= data.len() as f64;
                lossless.push(LosslessTile {
                    rect,
                    clearcodec: data,
                    refresh: true,
                });
            }
            if !cheap_left {
                for index in costly {
                    if self.refresh_tokens <= reserve {
                        break;
                    }
                    let rect = self.tile_rect(index);
                    let data = self.encode_lossless(frame, stride, rect);
                    self.refresh_tokens -= data.len() as f64;
                    lossless.push(LosslessTile {
                        rect,
                        clearcodec: data,
                        refresh: true,
                    });
                }
            }
        }

        // H.264 is painted over every tile it owns once it is encoded at all,
        // and only encoded when one of its tiles actually changed. A tile
        // going lossless in this frame is left out of its region.
        if !h264_tiles.is_empty() {
            let mut taken = vec![false; self.tiles.len()];
            for &index in &h264_tiles {
                taken[index] = true;
            }
            for tile in &lossless {
                taken[self.tile_index(tile.rect)] = true;
            }
            for (index, tile) in self.tiles.iter().enumerate() {
                if tile.owner == Owner::H264 && !taken[index] {
                    h264_tiles.push(index);
                }
            }
            h264_tiles.sort_unstable();
        }
        let h264_regions = self.merge_rows(&h264_tiles);

        FramePlan {
            h264_regions,
            lossless,
            h264_tiles,
            fingerprints,
        }
    }

    /// Record what reached the client. `h264_sent` is false when the encoder
    /// skipped the picture, leaving those tiles to go again next frame.
    pub fn committed(&mut self, plan: &FramePlan, h264_sent: bool, now: Instant) {
        self.stats.frames += 1;
        if h264_sent && !plan.h264_tiles.is_empty() {
            self.stats.h264_frames += 1;
            for &index in &plan.h264_tiles {
                let tile = &mut self.tiles[index];
                if tile.owner != Owner::H264 || tile.sent != Some(plan.fingerprints[index]) {
                    tile.lossy_since = Some(now);
                }
                tile.owner = Owner::H264;
                tile.sent = Some(plan.fingerprints[index]);
                self.stats.h264_tiles += 1;
            }
        }
        for lossless in &plan.lossless {
            let index = self.tile_index(lossless.rect);
            let tile = &mut self.tiles[index];
            tile.owner = Owner::Lossless;
            tile.sent = Some(plan.fingerprints[index]);
            tile.lossy_since = None;
            if lossless.refresh {
                self.stats.refresh_tiles += 1;
                self.stats.refresh_bytes += lossless.clearcodec.len() as u64;
            } else {
                self.stats.lossless_tiles += 1;
                self.stats.lossless_bytes += lossless.clearcodec.len() as u64;
            }
        }
        debug!(
            h264_tiles = if h264_sent { plan.h264_tiles.len() } else { 0 },
            h264_regions = plan.h264_regions.len(),
            lossless_tiles = plan.lossless.iter().filter(|t| !t.refresh).count(),
            refresh_tiles = plan.lossless.iter().filter(|t| t.refresh).count(),
            lossless_bytes = plan.lossless_bytes(),
            "Multicodec frame"
        );
    }

    fn tile_index(&self, rect: TileRect) -> usize {
        usize::from(rect.y) / TILE * self.columns + usize::from(rect.x) / TILE
    }

    fn refresh_bytes_per_second(&self) -> f64 {
        f64::from(self.config.refresh_kbps) * 1000.0 / 8.0
    }

    fn refill_refresh_tokens(&mut self, now: Instant) {
        let rate = self.refresh_bytes_per_second();
        let elapsed = self
            .refreshed_at
            .map_or(0.0, |at| now.duration_since(at).as_secs_f64());
        self.refreshed_at = Some(now);
        // Bank up to a second of credit across refresh batches.
        self.refresh_tokens = (self.refresh_tokens + rate * elapsed).min(rate);
    }

    fn encode_lossless(&mut self, frame: &[u8], stride: usize, rect: TileRect) -> Vec<u8> {
        let pixels = tile_pixels(frame, stride, rect);
        self.clearcodec.encode(&pixels, rect.width, rect.height)
    }

    fn costly(&mut self, index: usize, frame: &[u8], stride: usize) -> bool {
        if self.tiles[index].costly {
            return true;
        }
        let rect = self.tile_rect(index);
        let pixels = tile_pixels(frame, stride, rect);
        let size = self.probe.encode(&pixels, rect.width, rect.height).len();
        if size <= self.config.lossless_tile_max_bytes as usize {
            return false;
        }
        // Don't re-encode deferred photos on every refresh. A tile of at most
        // 1024 pixels can get cheaper on the next ClearCodec glyph cache hit.
        self.tiles[index].costly = usize::from(rect.width) * usize::from(rect.height) > 1024;
        true
    }

    /// Merge horizontally adjacent tiles of each row into one rectangle, then
    /// identical runs of consecutive rows into one: disjoint by construction.
    fn merge_rows(&self, sorted_tiles: &[usize]) -> Vec<TileRect> {
        let mut runs: Vec<(usize, usize, usize)> = Vec::new(); // (row, first col, last col)
        for &index in sorted_tiles {
            let (column, row) = (index % self.columns, index / self.columns);
            match runs.last_mut() {
                Some((r, _, last)) if *r == row && *last + 1 == column => *last = column,
                _ => runs.push((row, column, column)),
            }
        }
        let mut rects: Vec<(usize, usize, usize, usize)> = Vec::new(); // (first row, last row, first col, last col)
        for (row, first, last) in runs {
            if let Some(rect) = rects
                .iter_mut()
                .find(|r| r.1 + 1 == row && r.2 == first && r.3 == last)
            {
                rect.1 = row;
            } else {
                rects.push((row, row, first, last));
            }
        }
        rects
            .into_iter()
            .map(|(top_row, bottom_row, first, last)| {
                let x = first * TILE;
                let y = top_row * TILE;
                let right = ((last + 1) * TILE).min(self.width);
                let bottom = ((bottom_row + 1) * TILE).min(self.height);
                TileRect {
                    x: x as u16,
                    y: y as u16,
                    width: (right - x) as u16,
                    height: (bottom - y) as u16,
                }
            })
            .collect()
    }
}

fn tile_pixels(frame: &[u8], stride: usize, rect: TileRect) -> Vec<u8> {
    let (x, y) = (usize::from(rect.x), usize::from(rect.y));
    let (w, h) = (usize::from(rect.width), usize::from(rect.height));
    let mut pixels = Vec::with_capacity(w * h * 4);
    for row in 0..h {
        let start = (y + row) * stride + x * 4;
        pixels.extend_from_slice(&frame[start..start + w * 4]);
    }
    pixels
}

/// Fingerprint of one tile's pixels: any change to any pixel changes it.
pub(crate) fn fingerprint(frame: &[u8], stride: usize, rect: TileRect) -> u64 {
    let (x, y) = (usize::from(rect.x), usize::from(rect.y));
    let row_bytes = usize::from(rect.width) * 4;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for row in 0..usize::from(rect.height) {
        let start = (y + row) * stride + x * 4;
        for word in frame[start..start + row_bytes].chunks(8) {
            let mut bytes = [0u8; 8];
            bytes[..word.len()].copy_from_slice(word);
            // xor, odd multiply and rotate are each bijective, so changing
            // any one word always changes the result.
            hash = (hash ^ u64::from_le_bytes(bytes))
                .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                .rotate_left(29);
        }
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: usize = 256;
    const H: usize = 192;

    fn frame(fill: u8) -> Vec<u8> {
        vec![fill; W * H * 4]
    }

    fn paint(frame: &mut [u8], x: usize, y: usize, w: usize, h: usize, value: u8) {
        for row in y..y + h {
            frame[(row * W + x) * 4..(row * W + x + w) * 4].fill(value);
        }
    }

    fn engine() -> MulticodecEngine {
        MulticodecEngine::new(MulticodecConfig::default(), W as u16, H as u16)
    }

    #[test]
    fn first_frame_goes_h264_then_settles_to_lossless() {
        let mut e = engine();
        let t0 = Instant::now();
        let f = frame(10);
        let plan = e.plan(&f, W * 4, t0, Duration::ZERO, false);
        assert_eq!(
            plan.h264_regions,
            vec![TileRect {
                x: 0,
                y: 0,
                width: 256,
                height: 192
            }]
        );
        assert!(plan.lossless.is_empty());
        e.committed(&plan, true, t0);

        // Nothing changed and not settled yet: nothing to send.
        let plan = e.plan(
            &f,
            W * 4,
            t0 + Duration::from_millis(50),
            Duration::ZERO,
            false,
        );
        assert!(plan.is_empty());

        // After the settle time the tiles are refreshed to lossless within
        // the budget, and none of them is repainted by H.264.
        let t1 = t0 + Duration::from_secs(2);
        let plan = e.plan(&f, W * 4, t1, Duration::ZERO, false);
        assert!(plan.h264_regions.is_empty());
        assert!(!plan.lossless.is_empty());
        assert!(plan.lossless.iter().all(|t| t.refresh));
        e.committed(&plan, false, t1);
        assert!(e.stats().refresh_tiles > 0);
    }

    #[test]
    fn a_small_change_goes_lossless_and_leaves_h264_alone() {
        let mut e = engine();
        let t0 = Instant::now();
        let mut f = frame(10);
        let plan = e.plan(&f, W * 4, t0, Duration::ZERO, false);
        e.committed(&plan, true, t0);
        // Settle and refresh everything.
        let mut t = t0;
        for _ in 0..20 {
            t += Duration::from_secs(1);
            let plan = e.plan(&f, W * 4, t, Duration::ZERO, false);
            e.committed(&plan, false, t);
        }
        // Type a character in one tile.
        paint(&mut f, 70, 70, 8, 12, 200);
        t += Duration::from_millis(40);
        let plan = e.plan(&f, W * 4, t, Duration::ZERO, false);
        assert!(plan.h264_regions.is_empty());
        assert_eq!(plan.lossless.len(), 1);
        assert_eq!(
            plan.lossless[0].rect,
            TileRect {
                x: 64,
                y: 64,
                width: 64,
                height: 64
            }
        );
        assert!(!plan.lossless[0].refresh);
    }

    #[test]
    fn a_tile_that_keeps_changing_moves_to_h264_and_only_its_area_is_painted() {
        let mut e = engine();
        let mut t = Instant::now();
        let mut f = frame(10);
        let plan = e.plan(&f, W * 4, t, Duration::ZERO, false);
        e.committed(&plan, true, t);
        for _ in 0..20 {
            t += Duration::from_secs(1);
            let plan = e.plan(&f, W * 4, t, Duration::ZERO, false);
            e.committed(&plan, false, t);
        }
        // Animate one tile every 33 ms for 0.6 s.
        let mut last = FramePlan::default();
        for step in 0..18u8 {
            paint(&mut f, 130, 10, 40, 40, step.wrapping_mul(13));
            t += Duration::from_millis(33);
            last = e.plan(&f, W * 4, t, Duration::ZERO, false);
            e.committed(&last, true, t);
        }
        assert_eq!(
            last.h264_regions,
            vec![TileRect {
                x: 128,
                y: 0,
                width: 64,
                height: 64
            }]
        );
        assert!(last.lossless.is_empty());
    }

    #[test]
    fn photo_like_tiles_go_h264_even_when_they_change_once() {
        let mut e = engine();
        let mut t = Instant::now();
        let mut f = frame(10);
        let plan = e.plan(&f, W * 4, t, Duration::ZERO, false);
        e.committed(&plan, true, t);
        for _ in 0..20 {
            t += Duration::from_secs(1);
            let plan = e.plan(&f, W * 4, t, Duration::ZERO, false);
            e.committed(&plan, false, t);
        }
        // Noise in one tile: expensive for ClearCodec.
        let mut seed = 12345u32;
        for row in 0..64 {
            for col in 0..64 {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let at = (row * W + col) * 4;
                f[at..at + 3].copy_from_slice(&seed.to_le_bytes()[..3]);
            }
        }
        t += Duration::from_millis(40);
        let plan = e.plan(&f, W * 4, t, Duration::ZERO, false);
        assert_eq!(
            plan.h264_regions,
            vec![TileRect {
                x: 0,
                y: 0,
                width: 64,
                height: 64
            }]
        );
    }

    #[test]
    fn a_glyph_cache_hit_can_make_an_edge_tile_cheap() {
        let mut e = MulticodecEngine::new(MulticodecConfig::default(), 64, 16);
        e.config.lossless_tile_max_bytes = 512;
        let mut f = vec![0; 64 * 16 * 4];
        for pair in f.chunks_exact_mut(8) {
            pair[0] = 255;
        }
        assert!(e.costly(0, &f, 64 * 4));
        assert!(!e.costly(0, &f, 64 * 4));
    }

    #[test]
    fn a_deferred_tile_regains_priority_when_its_contents_get_cheaper() {
        let mut e = engine();
        e.config.refresh_kbps = 100;
        let mut f = frame(0);
        for pair in f.chunks_exact_mut(8) {
            pair[0] = 255; // alternating pixels make every tile expensive
        }
        let mut t = Instant::now();
        let plan = e.plan(&f, W * 4, t, Duration::ZERO, false);
        e.committed(&plan, true, t);

        t += Duration::from_millis(250);
        let plan = e.plan(&f, W * 4, t, Duration::ZERO, false);
        assert_eq!(plan.lossless.len(), 1);
        e.committed(&plan, false, t);

        paint(&mut f, 128, 0, 64, 64, 10);
        t += Duration::from_millis(250);
        let plan = e.plan(&f, W * 4, t, Duration::ZERO, false);
        e.committed(&plan, true, t);

        t += Duration::from_secs(1);
        let plan = e.plan(&f, W * 4, t, Duration::ZERO, false);
        assert_eq!(plan.lossless[0].rect, e.tile_rect(2));
    }

    #[test]
    fn refreshes_keep_unused_credit_for_the_next_batch() {
        let mut e = engine();
        e.set_refresh_fps(45);
        let mut f = frame(0);
        for pair in f.chunks_exact_mut(8) {
            pair[0] = 255; // Make the full refresh larger than one batch.
        }
        let mut t = Instant::now();
        let first = e.plan(&f, W * 4, t, Duration::ZERO, false);
        e.committed(&first, true, t);

        t += Duration::from_secs(2);
        let batch = e.plan(&f, W * 4, t, Duration::ZERO, false);
        let bytes = batch.lossless_bytes();
        assert!(bytes >= 64 * 1024);
        assert!(bytes - batch.lossless.last().unwrap().clearcodec.len() < 64 * 1024);
        e.committed(&batch, false, t);
        assert!(e.refresh_due(t, Duration::ZERO));

        // No time for a refill. A new update goes first, followed by more
        // of the settled tiles using the remaining credit.
        paint(&mut f, 0, 0, 64, 64, 10);
        let change = e.plan(&f, W * 4, t, Duration::ZERO, false);
        assert!(!change.lossless[0].refresh);
        assert!(change.lossless[1].refresh);
    }

    #[test]
    fn the_batch_limit_keeps_up_with_the_idle_refresh_rate() {
        let mut e = engine();
        e.set_refresh_fps(1);
        assert_eq!(e.refresh_batch_bytes, 250_000.0);
        e.config.refresh_kbps = 10_000;
        e.set_refresh_fps(5);
        assert_eq!(e.refresh_batch_bytes, 250_000.0);
    }

    #[test]
    fn a_backlogged_client_gets_no_refreshes() {
        let mut e = engine();
        let t0 = Instant::now();
        let f = frame(10);
        let plan = e.plan(&f, W * 4, t0, Duration::ZERO, false);
        e.committed(&plan, true, t0);
        let plan = e.plan(&f, W * 4, t0 + Duration::from_secs(2), Duration::ZERO, true);
        assert!(plan.is_empty());
        assert!(e.refresh_due(t0 + Duration::from_secs(2), Duration::ZERO));
    }

    #[test]
    fn sent_tiles_carry_consecutive_clearcodec_sequence_numbers() {
        let mut e = engine();
        let mut t = Instant::now();
        let mut f = frame(10);
        let plan = e.plan(&f, W * 4, t, Duration::ZERO, false);
        e.committed(&plan, true, t);
        // A photo-like tile (probed, not sent) between text-like ones.
        let mut seed = 7u32;
        for row in 0..64 {
            for col in 64..128 {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let at = (row * W + col) * 4;
                f[at..at + 3].copy_from_slice(&seed.to_le_bytes()[..3]);
            }
        }
        paint(&mut f, 10, 10, 20, 20, 90);
        paint(&mut f, 140, 70, 20, 20, 90);
        let mut sequence = Vec::new();
        for _ in 0..40 {
            t += Duration::from_millis(500);
            let plan = e.plan(&f, W * 4, t, Duration::ZERO, false);
            sequence.extend(plan.lossless.iter().map(|tile| tile.clearcodec[1]));
            e.committed(&plan, false, t);
        }
        assert!(sequence.len() >= 2);
        for pair in sequence.windows(2) {
            assert_eq!(pair[1], pair[0].wrapping_add(1), "{sequence:?}");
        }
    }

    #[test]
    fn merged_regions_are_disjoint_and_cover_the_tiles() {
        let e = MulticodecEngine::new(MulticodecConfig::default(), 200, 150);
        // Columns 0..4 (last one 8 px wide), rows 0..3 (last one 22 px tall).
        let tiles = [0, 1, 4, 5, 8, 9, 3, 7, 11];
        let mut sorted = tiles.to_vec();
        sorted.sort_unstable();
        let rects = e.merge_rows(&sorted);
        let area: usize = rects
            .iter()
            .map(|r| usize::from(r.width) * usize::from(r.height))
            .sum();
        let expected: usize = sorted
            .iter()
            .map(|&i| {
                let r = e.tile_rect(i);
                usize::from(r.width) * usize::from(r.height)
            })
            .sum();
        assert_eq!(area, expected);
        for (i, a) in rects.iter().enumerate() {
            for b in &rects[i + 1..] {
                let overlap_x = a.x < b.x + b.width && b.x < a.x + a.width;
                let overlap_y = a.y < b.y + b.height && b.y < a.y + a.height;
                assert!(!(overlap_x && overlap_y), "{a:?} overlaps {b:?}");
            }
        }
    }
}
