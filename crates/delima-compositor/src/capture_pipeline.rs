//! Shared capture render pipeline.
//!
//! Every capture consumer of the same output, size, scale and cursor mode
//! shares one offscreen render target and one damage history. The scene is
//! rendered at most once per compatible key per damage epoch; consumers then
//! copy from the shared GPU texture (DMA-BUF) or share one CPU readback per
//! key (legacy CHFR, shm fallbacks) while keeping independent pacing, queues
//! and per-buffer damage ledgers.
//!
//! A compatibility key is `(canonical output, logical origin, physical size,
//! scale, include_cursor)`. Consumers with different keys (for example cursor
//! on vs off) intentionally get separate targets. A render is triggered only
//! when an active consumer requests it and the shared scene/cursor epoch
//! changed; the tracker's damage is bounded to changed pixels and the first
//! render is full-output.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
use smithay::backend::renderer::sync::SyncPoint;
use smithay::backend::renderer::utils::draw_render_elements;
use smithay::backend::renderer::{Bind, Frame, Offscreen, Renderer};
use smithay::utils::{
    Buffer as BufferCoord, Logical, Physical, Point, Rectangle, Scale as RenderScale, Size,
    Transform,
};

use crate::scene::{BACKDROP, Scene, capture_output_elements, screenshot_fourcc};
use crate::state::State;

/// Delay before mapping a shared CPU readback. Mirrors the legacy CHFR
/// pipeline so the GPU has one display frame to finish before `map_texture`.
pub(crate) const READBACK_DELAY: Duration = Duration::from_millis(16);
/// Bound on retained shared render damage records. A consumer older than the
/// retained history falls back to full damage instead of risking stale pixels.
const MAX_DAMAGE_HISTORY: usize = 240;

/// Compatibility key for one shared capture render.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CaptureKey {
    pub output: String,
    pub origin: Point<i32, Logical>,
    pub size: Size<i32, Physical>,
    pub scale_bits: u64,
    pub include_cursor: bool,
}

impl CaptureKey {
    pub(crate) fn new(
        output: impl Into<String>,
        origin: Point<i32, Logical>,
        size: Size<i32, Physical>,
        scale: f64,
        include_cursor: bool,
    ) -> Self {
        Self {
            output: output.into(),
            origin,
            size,
            scale_bits: scale.to_bits(),
            include_cursor,
        }
    }

    pub(crate) fn same_render(&self, other: &Self) -> bool {
        self.output == other.output
            && self.origin == other.origin
            && self.size == other.size
            && self.scale_bits == other.scale_bits
            && self.include_cursor == other.include_cursor
    }

    /// Builds a key with a canonical output identity so CHFR consumers
    /// (monitor connector names) and Wayland capture consumers (`wl_output`
    /// names) share one target for the same physical output.
    pub(crate) fn from_state(
        state: &State,
        output: &str,
        origin: Point<i32, Logical>,
        size: Size<i32, Physical>,
        scale: f64,
        include_cursor: bool,
    ) -> Self {
        let output = canonical_output_name(state, output, origin, size, scale);
        Self::new(output, origin, size, scale, include_cursor)
    }
}

fn output_geometry_matches(
    output: &smithay::output::Output,
    origin: Point<i32, Logical>,
    size: Size<i32, Physical>,
    scale: f64,
) -> bool {
    let mode_matches = output
        .current_mode()
        .is_some_and(|mode| mode.size.w == size.w && mode.size.h == size.h);
    let location_matches = output.current_location() == origin;
    let output_scale = output.current_scale().fractional_scale();
    let scale_matches = (output_scale - scale).abs() < 1e-6;
    mode_matches && location_matches && scale_matches
}

/// Maps a monitor connector or Wayland output name to the canonical
/// `wl_output` name when both describe the same output geometry.
fn canonical_output_name(
    state: &State,
    requested: &str,
    origin: Point<i32, Logical>,
    size: Size<i32, Physical>,
    scale: f64,
) -> String {
    let primary = state.output();
    let outputs = std::iter::once(primary).chain(
        state
            .space
            .outputs()
            .filter(move |output| output.name() != primary.name()),
    );
    let mut geometry_match: Option<String> = None;
    for output in outputs {
        if output.name() == requested {
            return requested.to_owned();
        }
        if geometry_match.is_none()
            && output_geometry_matches(output, origin, size, scale)
        {
            geometry_match = Some(output.name());
        }
    }
    geometry_match.unwrap_or_else(|| requested.to_owned())
}

/// Shared CPU pixels in top-down RGBA8 order.
#[derive(Clone, Debug)]
pub(crate) struct SharedPixels {
    pub seq: u64,
    pub width: i32,
    pub height: i32,
    pub pixels: Arc<[u8]>,
}

/// A handle to the latest shared GPU render for a key.
#[derive(Clone, Debug)]
pub(crate) struct SharedRender {
    pub seq: u64,
    pub texture: GlesTexture,
}

/// Damage accumulated by the shared pipeline since a consumer's last frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DamageSince {
    Full,
    Regions(Vec<Rectangle<i32, Physical>>),
}

/// Result of asking for shared CPU pixels.
#[derive(Clone, Debug)]
pub(crate) enum CpuPixels {
    Ready(SharedPixels),
    Pending(Duration),
}

/// Counters for shared rendering, reads and consumer fan-out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CapturePipelineStats {
    /// Shared scene render passes.
    pub shared_renders: u64,
    /// Consumer requests served by reusing an already-rendered shared frame.
    pub shared_reuses: u64,
    /// Consumer deliveries (CHFR packets, image-copy frames, screencopy).
    pub consumer_deliveries: u64,
    /// Frames skipped or dropped because of pacing/backpressure.
    pub consumer_skips: u64,
    /// Shared GPU-to-CPU readbacks submitted.
    pub shared_readbacks: u64,
    /// Shared GPU-to-CPU bytes read back (once per key per change).
    pub readback_bytes: u64,
}

/// Output of one pipeline tick.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PipelineTick {
    pub stats: CapturePipelineStats,
    /// When a pending CPU readback should be collected.
    pub next_wake: Option<Duration>,
}

struct RenderRecord {
    seq: u64,
    damage: Vec<Rectangle<i32, Physical>>,
}

struct PendingCpuReadback {
    mapping: Option<crate::scene::PendingReadback>,
    seq: u64,
    submitted_at: Instant,
    /// GPU fence returned by the render that produced this readback. The PBO
    /// copy is only submitted after the fence reaches the CPU, so `map_texture`
    /// never blocks the compositor tick on a slow first frame.
    fence: Option<SyncPoint>,
    /// Whether `submit_texture_readback` has run for `seq`.
    submitted: bool,
}

impl PendingCpuReadback {
    fn fence_ready(&self) -> bool {
        self.fence.as_ref().is_none_or(SyncPoint::is_reached)
    }

    fn waiting_for_fence(&self) -> bool {
        !self.fence_ready()
    }
}

struct SharedTarget {
    key: CaptureKey,
    size: Size<i32, Physical>,
    /// Generation of this target within the pipeline; keeps sequence numbers
    /// globally monotonic so a recreated target never looks older than a
    /// consumer's saved sequence.
    generation: u64,
    texture: Option<GlesTexture>,
    tracker: Option<OutputDamageTracker>,
    tracker_mode: Option<(Size<i32, Physical>, u64)>,
    initialized: bool,
    rendered_scene_epoch: u64,
    rendered_cursor_epoch: u64,
    seq: u64,
    pending_fence: Option<SyncPoint>,
    damage_history: VecDeque<RenderRecord>,
    /// Highest sequence whose damage record was evicted from the history.
    dropped_through_seq: u64,
    cpu: Option<SharedPixels>,
    pending_cpu: Option<PendingCpuReadback>,
    synthetic: bool,
}

impl SharedTarget {
    fn new(key: CaptureKey, size: Size<i32, Physical>, generation: u64) -> Self {
        Self {
            key,
            size,
            generation,
            texture: None,
            tracker: None,
            tracker_mode: None,
            initialized: false,
            rendered_scene_epoch: u64::MAX,
            rendered_cursor_epoch: u64::MAX,
            seq: 0,
            pending_fence: None,
            damage_history: VecDeque::new(),
            dropped_through_seq: 0,
            cpu: None,
            pending_cpu: None,
            synthetic: false,
        }
    }

    fn record_render(&mut self, damage: Vec<Rectangle<i32, Physical>>) -> u64 {
        let local = (self.seq as u32).wrapping_add(1);
        self.seq = (self.generation << 32) | u64::from(local);
        self.damage_history.push_back(RenderRecord {
            seq: self.seq,
            damage,
        });
        while self.damage_history.len() > MAX_DAMAGE_HISTORY {
            if let Some(evicted) = self.damage_history.pop_front() {
                self.dropped_through_seq = self.dropped_through_seq.max(evicted.seq);
            }
        }
        self.cpu = None;
        // A PBO readback captures the texture contents at submission time.
        // Keep it alive while continuous damage renders newer sequences into
        // the target; otherwise the SHM path can never collect a frame.
        self.seq
    }
}

/// Compositor-owned shared capture renderer.
#[derive(Default)]
pub(crate) struct CapturePipeline {
    targets: Vec<SharedTarget>,
    active_keys: Vec<CaptureKey>,
    next_generation: u64,
    tick_stats: CapturePipelineStats,
    total_stats: CapturePipelineStats,
}

impl CapturePipeline {
    /// Starts a capture tick, clearing any stale state after a session lock.
    pub(crate) fn begin_tick(&mut self, state: &State) {
        self.active_keys.clear();
        if state.session_lock_active() {
            self.invalidate_all();
        }
    }

    /// Releases every shared GPU target, CPU readback and damage history.
    pub(crate) fn invalidate_all(&mut self) {
        self.targets.clear();
        self.active_keys.clear();
    }

    /// Keeps `key` alive for the duration of this tick. Targets not marked
    /// active by any consumer are released by [`Self::finish_tick`].
    pub(crate) fn mark_active(&mut self, key: &CaptureKey) {
        if !self.active_keys.iter().any(|active| active.same_render(key)) {
            self.active_keys.push(key.clone());
        }
    }

    pub(crate) fn record_delivery(&mut self) {
        self.tick_stats.consumer_deliveries += 1;
        self.total_stats.consumer_deliveries += 1;
    }

    pub(crate) fn record_skip(&mut self) {
        self.tick_stats.consumer_skips += 1;
        self.total_stats.consumer_skips += 1;
    }

    #[cfg(test)]
    pub(crate) fn totals(&self) -> CapturePipelineStats {
        self.total_stats
    }

    fn find_index(&self, key: &CaptureKey) -> Option<usize> {
        self.targets
            .iter()
            .position(|target| target.key.same_render(key))
    }

    fn target_mut(&mut self, key: &CaptureKey, size: Size<i32, Physical>) -> &mut SharedTarget {
        if let Some(index) = self.find_index(key) {
            if self.targets[index].size != size {
                let generation = self.next_generation;
                self.next_generation = self.next_generation.wrapping_add(1);
                self.targets[index] = SharedTarget::new(key.clone(), size, generation);
            }
            return &mut self.targets[index];
        }
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);
        self.targets
            .push(SharedTarget::new(key.clone(), size, generation));
        self.targets
            .last_mut()
            .expect("shared target was just pushed")
    }

    /// Ensures the shared target for `key` is rendered up to the current
    /// scene/cursor epoch when at least one consumer needs it. Returns the
    /// latest shared render sequence (unchanged when no new render was needed).
    pub(crate) fn ensure_render(
        &mut self,
        key: &CaptureKey,
        state: &State,
        renderer: &mut GlesRenderer,
        scene: &mut Scene,
    ) -> Result<SharedRender, String> {
        self.mark_active(key);
        let size = key.size;
        if size.w <= 0 || size.h <= 0 {
            return Err(format!("capture output has no area ({}x{})", size.w, size.h));
        }
        let target = self.target_mut(key, size);
        if target.synthetic {
            let generation = target.generation;
            *target = SharedTarget::new(key.clone(), size, generation);
        }
        let scene_epoch = state.scene_epoch();
        let cursor_epoch = state.cursor_epoch();
        let changed = !target.initialized
            || target.rendered_scene_epoch != scene_epoch
            || (key.include_cursor && target.rendered_cursor_epoch != cursor_epoch);
        if !changed {
            let texture = target
                .texture
                .clone()
                .ok_or_else(|| "shared capture texture is missing".to_owned())?;
            let seq = target.seq;
            self.tick_stats.shared_reuses += 1;
            self.total_stats.shared_reuses += 1;
            return Ok(SharedRender { seq, texture });
        }

        let elements = capture_output_elements(
            state,
            renderer,
            scene,
            key.origin,
            size,
            f64::from_bits(key.scale_bits),
            key.include_cursor,
        );
        let scale_bits = key.scale_bits;
        let mode = (size, scale_bits);
        if target.tracker_mode != Some(mode) {
            target.tracker_mode = Some(mode);
            target.tracker = Some(OutputDamageTracker::new(
                size,
                RenderScale::from(f64::from_bits(scale_bits)),
                Transform::Normal,
            ));
            target.initialized = false;
            target.damage_history.clear();
            target.dropped_through_seq = 0;
            target.seq = 0;
            target.pending_fence = None;
            target.cpu = None;
            target.pending_cpu = None;
        }
        let tracker_damage = {
            let tracker = target
                .tracker
                .as_mut()
                .expect("tracker was just installed");
            let (tracker_damage, _) = tracker
                .damage_output(1, &elements)
                .map_err(|_| "capture damage tracker is not initialized".to_owned())?;
            tracker_damage.cloned().unwrap_or_default()
        };
        let Some(damage) = resolve_shared_render_damage(target.initialized, tracker_damage, size)
        else {
            // The epoch changed but the actual capture elements (including a
            // cursor moved outside this output or hidden) did not change any
            // pixels. Reuse the target without a GPU render or full damage.
            target.rendered_scene_epoch = scene_epoch;
            target.rendered_cursor_epoch = cursor_epoch;
            let texture = target
                .texture
                .clone()
                .ok_or_else(|| "shared capture texture is missing".to_owned())?;
            let seq = target.seq;
            self.tick_stats.shared_reuses += 1;
            self.total_stats.shared_reuses += 1;
            return Ok(SharedRender { seq, texture });
        };

        if target.texture.is_none() {
            let texture = renderer
                .create_buffer(
                    screenshot_fourcc(),
                    Size::<i32, BufferCoord>::from((size.w, size.h)),
                )
                .map_err(|error| format!("shared capture target allocation: {error:?}"))?;
            target.texture = Some(texture);
        }
        let render_result = {
            let texture = target
                .texture
                .as_mut()
                .expect("shared texture was just created");
            let mut framebuffer = renderer
                .bind(texture)
                .map_err(|error| format!("bind shared capture target: {error:?}"))?;
            (|| -> Result<SyncPoint, String> {
                let mut frame = renderer
                    .render(&mut framebuffer, size, Transform::Normal)
                    .map_err(|error| format!("render shared capture target: {error:?}"))?;
                frame
                    .clear(BACKDROP, &damage)
                    .map_err(|error| format!("clear shared capture target: {error:?}"))?;
                draw_render_elements(&mut frame, 1.0, &elements, &damage)
                    .map_err(|error| format!("draw shared capture target: {error:?}"))?;
                // Keep the GPU fence instead of dropping it: CPU readback is
                // deferred until the fence is reached, so the first capture
                // frame never stalls the compositor tick in `map_texture`.
                let sync = frame
                    .finish()
                    .map_err(|error| format!("finish shared capture target: {error:?}"))?;
                Ok(sync)
            })()
        };
        let sync = match render_result {
            Ok(sync) => sync,
            Err(error) => {
                target.initialized = false;
                return Err(error);
            }
        };
        target.pending_fence = (!sync.is_reached()).then_some(sync);
        target.initialized = true;
        target.rendered_scene_epoch = scene_epoch;
        target.rendered_cursor_epoch = cursor_epoch;
        let seq = target.record_render(damage);
        let texture = target
            .texture
            .clone()
            .ok_or_else(|| "shared capture texture is missing".to_owned())?;
        self.tick_stats.shared_renders += 1;
        self.total_stats.shared_renders += 1;
        Ok(SharedRender { seq, texture })
    }

    /// Test/solid-backend equivalent of [`Self::ensure_render`] with no GPU.
    #[cfg(test)]
    pub(crate) fn ensure_synthetic(
        &mut self,
        key: &CaptureKey,
        scene_epoch: u64,
        cursor_epoch: u64,
    ) -> u64 {
        self.ensure_synthetic_kind(key, scene_epoch, cursor_epoch, true)
    }

    /// Test-only shared render for a zero-copy DMA-BUF consumer: counts a
    /// render but performs no GPU-to-CPU readback.
    #[cfg(test)]
    pub(crate) fn ensure_synthetic_dmabuf(
        &mut self,
        key: &CaptureKey,
        scene_epoch: u64,
        cursor_epoch: u64,
    ) -> u64 {
        self.ensure_synthetic_kind(key, scene_epoch, cursor_epoch, false)
    }

    #[cfg(test)]
    fn ensure_synthetic_kind(
        &mut self,
        key: &CaptureKey,
        scene_epoch: u64,
        cursor_epoch: u64,
        readback: bool,
    ) -> u64 {
        self.mark_active(key);
        let size = key.size;
        let target = self.target_mut(key, size);
        target.synthetic = true;
        let changed = !target.initialized
            || target.rendered_scene_epoch != scene_epoch
            || (key.include_cursor && target.rendered_cursor_epoch != cursor_epoch);
        if !changed {
            let seq = target.seq;
            self.tick_stats.shared_reuses += 1;
            self.total_stats.shared_reuses += 1;
            return seq;
        }
        let damage = vec![Rectangle::from_size(size)];
        target.initialized = true;
        target.rendered_scene_epoch = scene_epoch;
        target.rendered_cursor_epoch = cursor_epoch;
        let seq = target.record_render(damage);
        if readback {
            let width = size.w.max(0) as usize;
            let height = size.h.max(0) as usize;
            let byte_len = width.saturating_mul(height).saturating_mul(4);
            let mut pixels = vec![0u8; byte_len];
            for pixel in pixels.as_chunks_mut::<4>().0 {
                *pixel = [0x20, 0x40, 0x60, 0xf0];
            }
            target.cpu = Some(SharedPixels {
                seq,
                width: size.w,
                height: size.h,
                pixels: pixels.into(),
            });
            self.tick_stats.shared_readbacks += 1;
            self.tick_stats.readback_bytes += byte_len as u64;
            self.total_stats.shared_readbacks += 1;
            self.total_stats.readback_bytes += byte_len as u64;
        }
        self.tick_stats.shared_renders += 1;
        self.total_stats.shared_renders += 1;
        seq
    }

    /// Records a synthetic shared change with explicit damage for pipeline
    /// unit tests (partial damage, skipped frames, accumulation).
    #[cfg(test)]
    pub(crate) fn publish_synthetic_damage(
        &mut self,
        key: &CaptureKey,
        damage: Vec<Rectangle<i32, Physical>>,
    ) -> u64 {
        self.mark_active(key);
        let size = key.size;
        let target = self.target_mut(key, size);
        target.synthetic = true;
        target.initialized = true;
        let damage = merge_damage(damage, size);
        let seq = target.record_render(damage);
        let width = size.w.max(0) as usize;
        let height = size.h.max(0) as usize;
        let byte_len = width.saturating_mul(height).saturating_mul(4);
        let mut pixels = vec![0u8; byte_len];
        for pixel in pixels.as_chunks_mut::<4>().0 {
            *pixel = [0x20, 0x40, 0x60, 0xf0];
        }
        target.cpu = Some(SharedPixels {
            seq,
            width: size.w,
            height: size.h,
            pixels: pixels.into(),
        });
        self.tick_stats.shared_renders += 1;
        self.total_stats.shared_renders += 1;
        seq
    }

    /// Damage that occurred after `after_seq` for `key`, or `Full` when the
    /// target/history is unknown or evicted.
    pub(crate) fn damage_since(&self, key: &CaptureKey, after_seq: u64) -> DamageSince {
        let Some(target) = self.find_index(key).map(|index| &self.targets[index]) else {
            return DamageSince::Full;
        };
        self.damage_between_target(target, after_seq, target.seq)
    }

    /// Damage recorded in `(after_seq, through_seq]`. Used when an SHM
    /// consumer collects a readback for an older sequence while newer renders
    /// are already in flight; the returned damage matches the returned
    /// pixels exactly instead of including later renders.
    pub(crate) fn damage_between(
        &self,
        key: &CaptureKey,
        after_seq: u64,
        through_seq: u64,
    ) -> DamageSince {
        let Some(target) = self.find_index(key).map(|index| &self.targets[index]) else {
            return DamageSince::Full;
        };
        self.damage_between_target(target, after_seq, through_seq)
    }

    fn damage_between_target(
        &self,
        target: &SharedTarget,
        after_seq: u64,
        through_seq: u64,
    ) -> DamageSince {
        if !target.initialized {
            return DamageSince::Full;
        }
        let through_seq = through_seq.min(target.seq);
        if after_seq >= through_seq {
            return DamageSince::Regions(Vec::new());
        }
        if after_seq < target.dropped_through_seq {
            return DamageSince::Full;
        }
        let mut rects = Vec::new();
        for record in &target.damage_history {
            if record.seq > after_seq && record.seq <= through_seq {
                rects.extend_from_slice(&record.damage);
            }
        }
        if rects.is_empty() && after_seq < through_seq {
            return DamageSince::Full;
        }
        DamageSince::Regions(merge_damage(rects, target.size))
    }

    pub(crate) fn current_seq(&self, key: &CaptureKey) -> Option<u64> {
        self.find_index(key).map(|index| self.targets[index].seq)
    }

    pub(crate) fn has_pending_cpu(&self, key: &CaptureKey) -> bool {
        self.find_index(key)
            .is_some_and(|index| self.targets[index].pending_cpu.is_some())
    }

    /// Whether a pending CPU readback is still waiting for its render fence
    /// before the PBO copy can be submitted.
    pub(crate) fn pending_cpu_waiting_for_fence(&self, key: &CaptureKey) -> bool {
        self.find_index(key).is_some_and(|index| {
            self.targets[index]
                .pending_cpu
                .as_ref()
                .is_some_and(PendingCpuReadback::waiting_for_fence)
        })
    }

    /// Whether the shared target is missing or its rendered scene/cursor
    /// epochs are stale relative to the compositor state.
    pub(crate) fn needs_render(&self, key: &CaptureKey, state: &State) -> bool {
        let Some(target) = self.find_index(key).map(|index| &self.targets[index]) else {
            return true;
        };
        !target.initialized
            || target.rendered_scene_epoch != state.scene_epoch()
            || (key.include_cursor && target.rendered_cursor_epoch != state.cursor_epoch())
    }

    /// Returns ready shared CPU pixels or submits/collects one readback for
    /// this key. Never runs per consumer.
    pub(crate) fn cpu_pixels(
        &mut self,
        key: &CaptureKey,
        renderer: &mut GlesRenderer,
    ) -> Result<CpuPixels, String> {
        self.mark_active(key);
        let index = self
            .find_index(key)
            .ok_or_else(|| "shared capture target is missing".to_owned())?;
        let target = &mut self.targets[index];
        let latest = target.seq;
        if target.synthetic {
            let Some(cpu) = target.cpu.clone() else {
                return Err("synthetic shared pixels are missing".to_owned());
            };
            return if cpu.seq == latest {
                Ok(CpuPixels::Ready(cpu))
            } else {
                Err("synthetic shared pixels are stale".to_owned())
            };
        }
        if let Some(cpu) = target.cpu.as_ref()
            && cpu.seq == latest
        {
            return Ok(CpuPixels::Ready(cpu.clone()));
        }
        if let Some(pending) = target.pending_cpu.as_ref() {
            let elapsed = pending.submitted_at.elapsed();
            if elapsed < READBACK_DELAY {
                return Ok(CpuPixels::Pending(READBACK_DELAY - elapsed));
            }
            if !pending.submitted {
                if !pending.fence_ready() {
                    return Ok(CpuPixels::Pending(Duration::from_millis(1)));
                }
                let pending = target.pending_cpu.take().expect("pending was present");
                let Some(texture) = target.texture.as_mut() else {
                    return Err("shared capture texture is missing".to_owned());
                };
                let mapping =
                    crate::scene::submit_texture_readback(renderer, texture, target.size)?;
                target.pending_cpu = Some(PendingCpuReadback {
                    mapping: Some(mapping),
                    seq: pending.seq,
                    submitted_at: Instant::now(),
                    fence: pending.fence,
                    submitted: true,
                });
                let bytes = (target.size.w.max(0) as u64)
                    * (target.size.h.max(0) as u64)
                    * 4;
                self.tick_stats.shared_readbacks += 1;
                self.tick_stats.readback_bytes += bytes;
                self.total_stats.shared_readbacks += 1;
                self.total_stats.readback_bytes += bytes;
                return Ok(CpuPixels::Pending(READBACK_DELAY));
            }
            let pending = target.pending_cpu.take().expect("pending was present");
            let pixels = match pending.mapping {
                Some(mapping) => crate::scene::collect_readback_pixels(renderer, mapping)?,
                #[cfg(test)]
                None => {
                    let bytes = (target.size.w.max(0) as usize)
                        * (target.size.h.max(0) as usize)
                        * 4;
                    vec![0u8; bytes]
                }
                #[cfg(not(test))]
                None => return Err("shared capture readback mapping is missing".to_owned()),
            };
            let cpu = SharedPixels {
                seq: pending.seq,
                width: target.size.w,
                height: target.size.h,
                pixels: pixels.into(),
            };
            target.cpu = Some(cpu.clone());
            return Ok(CpuPixels::Ready(cpu));
        }
        if target.texture.is_none() {
            return Err("shared capture texture is missing".to_owned());
        }
        let fence = target.pending_fence.take();
        let submitted = fence.is_none();
        let seq = latest;
        let submitted_at = Instant::now();
        if submitted {
            let texture = target.texture.as_mut().expect("texture was checked");
            let mapping = crate::scene::submit_texture_readback(renderer, texture, target.size)?;
            target.pending_cpu = Some(PendingCpuReadback {
                mapping: Some(mapping),
                seq,
                submitted_at,
                fence: None,
                submitted: true,
            });
            let bytes = (target.size.w.max(0) as u64)
                * (target.size.h.max(0) as u64)
                * 4;
            self.tick_stats.shared_readbacks += 1;
            self.tick_stats.readback_bytes += bytes;
            self.total_stats.shared_readbacks += 1;
            self.total_stats.readback_bytes += bytes;
            Ok(CpuPixels::Pending(READBACK_DELAY))
        } else {
            target.pending_cpu = Some(PendingCpuReadback {
                mapping: None,
                seq,
                submitted_at,
                fence,
                submitted: false,
            });
            Ok(CpuPixels::Pending(READBACK_DELAY))
        }
    }

    /// Test-only helper to model a PBO readback whose mapping has not been
    /// collected yet.
    #[cfg(test)]
    pub(crate) fn seed_pending_readback_for_test(
        &mut self,
        key: &CaptureKey,
        seq: u64,
        submitted_at: Instant,
    ) {
        let Some(index) = self.find_index(key) else {
            return;
        };
        self.targets[index].pending_cpu = Some(PendingCpuReadback {
            mapping: None,
            seq,
            submitted_at,
            fence: None,
            submitted: true,
        });
    }

    #[cfg(test)]
    pub(crate) fn pending_readback_seq_for_test(&self, key: &CaptureKey) -> Option<u64> {
        self.find_index(key)
            .and_then(|index| self.targets[index].pending_cpu.as_ref())
            .map(|pending| pending.seq)
    }

    #[cfg(test)]
    pub(crate) fn seed_unsubmitted_readback_for_test(
        &mut self,
        key: &CaptureKey,
        seq: u64,
        submitted_at: Instant,
    ) {
        let Some(index) = self.find_index(key) else {
            return;
        };
        self.targets[index].pending_cpu = Some(PendingCpuReadback {
            mapping: None,
            seq,
            submitted_at,
            fence: None,
            submitted: false,
        });
    }

    #[cfg(test)]
    pub(crate) fn readback_submitted_for_test(&self, key: &CaptureKey) -> Option<bool> {
        self.find_index(key)
            .and_then(|index| self.targets[index].pending_cpu.as_ref())
            .map(|pending| pending.submitted)
    }

    /// Returns CPU pixels only if they are already cached for the latest
    /// shared render (used by the test-only solid backend).
    #[cfg(test)]
    pub(crate) fn ready_cpu_pixels(&self, key: &CaptureKey) -> Option<SharedPixels> {
        let target = self.find_index(key).map(|index| &self.targets[index])?;
        target
            .cpu
            .as_ref()
            .filter(|cpu| cpu.seq == target.seq)
            .cloned()
    }

    /// Releases targets not marked active during this tick and returns the
    /// current tick's counters plus any readback wake deadline.
    pub(crate) fn finish_tick(&mut self) -> PipelineTick {
        self.targets
            .retain(|target| self.active_keys.iter().any(|key| key.same_render(&target.key)));
        let stats = std::mem::take(&mut self.tick_stats);
        let now = Instant::now();
        let next_wake = self
            .targets
            .iter()
            .filter_map(|target| target.pending_cpu.as_ref())
            .map(|pending| {
                if pending.waiting_for_fence() {
                    Duration::from_millis(1)
                } else {
                    READBACK_DELAY.saturating_sub(now.saturating_duration_since(pending.submitted_at))
                }
            })
            .min();
        self.active_keys.clear();
        PipelineTick { stats, next_wake }
    }
}

/// Selects the shared render damage for a capture epoch. `None` means the
/// tracker reported no changed pixels, so the cached shared texture is reused
/// without a GPU render (including cursor moves that did not affect this
/// output). The first render always reports full output damage.
fn resolve_shared_render_damage(
    initialized: bool,
    tracker_damage: Vec<Rectangle<i32, Physical>>,
    size: Size<i32, Physical>,
) -> Option<Vec<Rectangle<i32, Physical>>> {
    if !initialized {
        return Some(vec![Rectangle::from_size(size)]);
    }
    let merged = merge_damage(tracker_damage, size);
    (!merged.is_empty()).then_some(merged)
}

/// Clamps, drops empty rectangles, merges overlapping/touching rectangles and
/// returns deterministic top-to-bottom, left-to-right order.
pub(crate) fn merge_damage(
    rects: Vec<Rectangle<i32, Physical>>,
    size: Size<i32, Physical>,
) -> Vec<Rectangle<i32, Physical>> {
    let mut merged: Vec<Rectangle<i32, Physical>> = Vec::new();
    for mut rect in clamp_damage(&rects, size) {
        let mut index = 0;
        while index < merged.len() {
            if merged[index].overlaps_or_touches(rect) {
                rect = rect.merge(merged.remove(index));
            } else {
                index += 1;
            }
        }
        merged.push(rect);
    }
    merged.sort_by_key(|rect| (rect.loc.y, rect.loc.x, rect.size.h, rect.size.w));
    merged
}

fn clamp_damage(
    rects: &[Rectangle<i32, Physical>],
    size: Size<i32, Physical>,
) -> Vec<Rectangle<i32, Physical>> {
    let output = Rectangle::from_size(size);
    rects
        .iter()
        .filter_map(|rect| rect.intersection(output))
        .filter(|rect| rect.size.w > 0 && rect.size.h > 0)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(output: &str, include_cursor: bool) -> CaptureKey {
        CaptureKey::new(
            output,
            Point::from((0, 0)),
            Size::from((640, 480)),
            1.0,
            include_cursor,
        )
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
        Rectangle::new(Point::from((x, y)), Size::from((w, h)))
    }

    #[test]
    fn compatibility_key_separates_output_cursor_size_scale_and_origin() {
        let base = key("DP-1", false);
        assert!(base.same_render(&key("DP-1", false)));
        assert!(!base.same_render(&key("DP-1", true)));
        assert!(!base.same_render(&key("DP-2", false)));
        let scaled = CaptureKey::new(
            "DP-1",
            Point::from((0, 0)),
            Size::from((640, 480)),
            1.5,
            false,
        );
        assert!(!base.same_render(&scaled));
        let moved = CaptureKey::new(
            "DP-1",
            Point::from((10, 0)),
            Size::from((640, 480)),
            1.0,
            false,
        );
        assert!(!base.same_render(&moved));
        let resized = CaptureKey::new(
            "DP-1",
            Point::from((0, 0)),
            Size::from((800, 600)),
            1.0,
            false,
        );
        assert!(!base.same_render(&resized));
    }

    #[test]
    fn two_chfr_consumers_same_key_share_one_render_and_readback() {
        let mut pipeline = CapturePipeline::default();
        let shared = key("DP-1", false);
        let seq1 = pipeline.ensure_synthetic(&shared, 1, 0);
        let seq2 = pipeline.ensure_synthetic(&shared, 1, 0);
        assert_eq!(seq1, seq2, "second consumer reuses the shared render");
        let totals = pipeline.totals();
        assert_eq!(totals.shared_renders, 1);
        assert_eq!(totals.shared_reuses, 1);
        assert_eq!(totals.shared_readbacks, 1);
        assert_eq!(totals.readback_bytes, 640 * 480 * 4);
        // Independent queues do not share sequence numbers.
        let packets = [
            crate::capture_stream::build_region_packet(
                2,
                2,
                0,
                &pipeline.ready_cpu_pixels(&shared).unwrap().pixels,
                640,
                480,
                rect(0, 0, 2, 2),
            )
            .unwrap(),
            crate::capture_stream::build_region_packet(
                2,
                2,
                7,
                &pipeline.ready_cpu_pixels(&shared).unwrap().pixels,
                640,
                480,
                rect(4, 4, 2, 2),
            )
            .unwrap(),
        ];
        assert_ne!(&packets[0][12..16], &packets[1][12..16]);
        pipeline.finish_tick();
    }

    #[test]
    fn portal_and_native_dmabuf_consumers_share_render_with_zero_readback() {
        // Portal ScreenCast and native DMA-BUF recording use the same
        // ext-image-copy-capture service and compatibility key. One scene
        // render serves both; neither delivery requests CPU pixels.
        let mut pipeline = CapturePipeline::default();
        let shared = key("DP-1", true);
        let portal = pipeline.ensure_synthetic_dmabuf(&shared, 10, 20);
        let recorder = pipeline.ensure_synthetic_dmabuf(&shared, 10, 20);
        assert_eq!(portal, recorder, "same key reuses the shared render");
        pipeline.record_delivery();
        pipeline.record_delivery();
        let totals = pipeline.totals();
        assert_eq!(totals.shared_renders, 1);
        assert_eq!(totals.shared_reuses, 1);
        assert_eq!(totals.consumer_deliveries, 2);
        assert_eq!(totals.shared_readbacks, 0);
        assert_eq!(totals.readback_bytes, 0);
        pipeline.finish_tick();
    }

    #[test]
    fn bounded_cursor_damage_reuses_when_tracker_reports_no_change() {
        let output = Size::from((640, 480));
        let full = Rectangle::from_size(output);
        assert_eq!(
            resolve_shared_render_damage(false, vec![], output),
            Some(vec![full]),
            "first frame is full damage"
        );
        assert_eq!(
            resolve_shared_render_damage(true, vec![], output),
            None,
            "a cursor epoch change with no affected pixels performs no render"
        );
        let moved = rect(20, 30, 24, 24);
        assert_eq!(
            resolve_shared_render_damage(true, vec![moved], output),
            Some(vec![moved]),
            "cursor movement damage stays bounded to the cursor rectangles"
        );
    }

    #[test]
    fn chfr_and_dmabuf_consumer_same_key_render_scene_once() {
        let mut pipeline = CapturePipeline::default();
        let shared = key("DP-1", true);
        let first = pipeline.ensure_synthetic(&shared, 4, 9);
        // DMA-BUF consumer reuses the same texture; it does not request CPU
        // pixels and records zero readback for its delivery.
        let render = pipeline.ensure_synthetic(&shared, 4, 9);
        assert_eq!(first, render);
        pipeline.record_delivery();
        pipeline.record_delivery();
        let totals = pipeline.totals();
        assert_eq!(totals.shared_renders, 1);
        assert_eq!(totals.consumer_deliveries, 2);
        assert_eq!(totals.shared_readbacks, 1);
        assert_eq!(totals.readback_bytes, 640 * 480 * 4);
        pipeline.finish_tick();
    }

    #[test]
    fn cursor_off_and_on_use_separate_keys() {
        let mut pipeline = CapturePipeline::default();
        let off = key("DP-1", false);
        let on = key("DP-1", true);
        let a = pipeline.ensure_synthetic(&off, 1, 1);
        let b = pipeline.ensure_synthetic(&on, 1, 1);
        assert!(b > a, "separate keys carry separate sequences");
        assert_eq!(pipeline.totals().shared_renders, 2);
        // Cursor-only epoch change re-renders only the cursor-inclusive key.
        let b2 = pipeline.ensure_synthetic(&on, 1, 2);
        let a2 = pipeline.ensure_synthetic(&off, 1, 2);
        assert!(b2 > b);
        assert_eq!(a2, a);
        assert_eq!(pipeline.totals().shared_renders, 3);
        pipeline.finish_tick();
    }

    #[test]
    fn skipped_consumer_accumulates_all_damage_since_last_delivery() {
        let mut pipeline = CapturePipeline::default();
        let shared = key("DP-1", false);
        let seq0 = pipeline.ensure_synthetic(&shared, 1, 0);
        let d1 = rect(10, 10, 20, 20);
        let seq1 = pipeline.publish_synthetic_damage(&shared, vec![d1]);
        let d2 = rect(100, 50, 10, 10);
        let seq2 = pipeline.publish_synthetic_damage(&shared, vec![d2]);
        assert_eq!(pipeline.damage_since(&shared, seq0), DamageSince::Regions(
            merge_damage(vec![d1, d2], Size::from((640, 480)))
        ));
        assert_eq!(pipeline.damage_since(&shared, seq1), DamageSince::Regions(vec![d2]));
        assert_eq!(pipeline.damage_since(&shared, seq2), DamageSince::Regions(vec![]));
        assert!(seq1 > seq0 && seq2 > seq1);
        pipeline.finish_tick();
    }

    #[test]
    fn pending_readback_survives_continuous_renders_and_matches_its_damage() {
        let mut pipeline = CapturePipeline::default();
        let shared = key("DP-1", false);
        let stale = key("DP-2", false);
        let first = pipeline.ensure_synthetic_dmabuf(&shared, 1, 0);
        let submitted_at = Instant::now()
            .checked_sub(READBACK_DELAY + Duration::from_millis(1))
            .unwrap_or_else(Instant::now);
        pipeline.seed_pending_readback_for_test(&shared, first, submitted_at);

        let d1 = rect(10, 10, 20, 20);
        let d2 = rect(20, 20, 20, 20);
        let seq2 = pipeline.publish_synthetic_damage(&shared, vec![d1]);
        let seq3 = pipeline.publish_synthetic_damage(&shared, vec![d2]);
        assert!(seq2 > first && seq3 > seq2);
        assert_eq!(
            pipeline.pending_readback_seq_for_test(&shared),
            Some(first),
            "a newer render must not discard an in-flight PBO readback"
        );
        assert_eq!(
            pipeline.damage_between(&shared, first, seq2),
            DamageSince::Regions(vec![d1])
        );
        assert_eq!(
            pipeline.damage_between(&shared, first, seq3),
            DamageSince::Regions(merge_damage(
                vec![d1, d2],
                Size::from((640, 480))
            ))
        );
        assert_eq!(
            pipeline.damage_between(&shared, seq2, seq3),
            DamageSince::Regions(vec![d2])
        );
        assert_eq!(pipeline.damage_between(&stale, first, seq3), DamageSince::Full);
        pipeline.finish_tick();
    }

    #[test]
    fn full_damage_fallback_on_unknown_or_evicted_history() {
        let mut pipeline = CapturePipeline::default();
        let shared = key("DP-1", false);
        let unknown = key("DP-2", false);
        assert_eq!(pipeline.damage_since(&unknown, 1), DamageSince::Full);
        let first = pipeline.ensure_synthetic(&shared, 1, 0);
        assert_eq!(pipeline.damage_since(&shared, first), DamageSince::Regions(vec![]));
        let mut seq = first;
        for index in 0..(MAX_DAMAGE_HISTORY as i32 + 2) {
            seq = pipeline.publish_synthetic_damage(
                &shared,
                vec![rect(index, 0, 1, 1)],
            );
        }
        assert_eq!(pipeline.damage_since(&shared, first), DamageSince::Full);
        assert_eq!(pipeline.damage_since(&shared, seq), DamageSince::Regions(vec![]));
        pipeline.finish_tick();
    }

    #[test]
    fn finish_tick_releases_targets_not_marked_active() {
        let mut pipeline = CapturePipeline::default();
        let shared = key("DP-1", false);
        let seq = pipeline.ensure_synthetic(&shared, 1, 0);
        let tick = pipeline.finish_tick();
        assert_eq!(tick.stats.shared_renders, 1);
        assert_eq!(pipeline.current_seq(&shared), Some(seq), "used this tick");
        // The next tick has no active consumer: the target is released.
        pipeline.finish_tick();
        assert_eq!(pipeline.current_seq(&shared), None, "idle targets are released");
        let next = pipeline.ensure_synthetic(&shared, 1, 0);
        assert!(next > seq, "a released target renders fresh with new history");
    }

    #[test]
    fn stalled_consumer_skip_does_not_block_other_consumers_or_force_idle_renders() {
        let mut pipeline = CapturePipeline::default();
        let shared = key("DP-1", false);
        let seq1 = pipeline.ensure_synthetic(&shared, 1, 0);
        // Two consumers share the first render.
        pipeline.record_delivery();
        pipeline.record_delivery();
        let after_first = pipeline.totals();
        assert_eq!(after_first.shared_renders, 1);
        assert_eq!(after_first.shared_readbacks, 1);

        // Consumer B is full/stalled and skips; A wakes on a change.
        pipeline.record_skip();
        let seq2 = pipeline.ensure_synthetic(&shared, 2, 0);
        assert!(seq2 > seq1);
        pipeline.record_delivery();
        let totals = pipeline.totals();
        assert_eq!(totals.shared_renders, 2, "one render for the change");
        assert_eq!(totals.consumer_deliveries, 3);
        assert_eq!(totals.consumer_skips, 1);
        // B's damage since its last delivery still covers both changes.
        assert!(!matches!(
            &pipeline.damage_since(&shared, seq1),
            DamageSince::Regions(rects) if rects.is_empty()
        ));
        pipeline.finish_tick();
    }

    #[test]
    fn invalidate_all_drops_targets_and_forces_full_damage() {
        let mut pipeline = CapturePipeline::default();
        let shared = key("DP-1", false);
        let seq = pipeline.ensure_synthetic(&shared, 1, 0);
        assert_eq!(pipeline.damage_since(&shared, seq), DamageSince::Regions(vec![]));
        pipeline.invalidate_all();
        assert_eq!(pipeline.current_seq(&shared), None);
        assert_eq!(pipeline.damage_since(&shared, seq), DamageSince::Full);
    }

    #[test]
    fn changed_mode_size_creates_a_fresh_history() {
        let mut pipeline = CapturePipeline::default();
        let old = key("DP-1", false);
        let first = pipeline.ensure_synthetic(&old, 1, 0);
        pipeline.finish_tick();
        let new = CaptureKey::new(
            "DP-1",
            Point::from((0, 0)),
            Size::from((800, 600)),
            1.0,
            false,
        );
        let seq = pipeline.ensure_synthetic(&new, 1, 0);
        assert!(seq > first, "a new generation renders fresh with a new sequence");
        pipeline.finish_tick();
        assert_eq!(pipeline.damage_since(&old, first), DamageSince::Full);
        assert_eq!(pipeline.damage_since(&new, seq), DamageSince::Regions(vec![]));
    }

    #[test]
    fn deferred_readback_keeps_waking_until_fence_reaches_cpu() {
        let mut pipeline = CapturePipeline::default();
        let shared = key("DP-1", false);
        let first = pipeline.ensure_synthetic_dmabuf(&shared, 1, 0);
        let submitted_at = Instant::now()
            .checked_sub(READBACK_DELAY + Duration::from_millis(1))
            .unwrap_or_else(Instant::now);
        pipeline.seed_unsubmitted_readback_for_test(&shared, first, submitted_at);
        assert_eq!(pipeline.readback_submitted_for_test(&shared), Some(false));
        let tick = pipeline.finish_tick();
        assert!(
            tick.next_wake.is_some(),
            "an unsubmitted fence readback must wake promptly without waiting for another event"
        );
        assert!(
            tick.next_wake.unwrap_or_default() <= Duration::from_millis(1),
            "fence wakeup must stay prompt"
        );
    }
}
