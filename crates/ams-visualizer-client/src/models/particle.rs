/// Message-flow particle. Stores the endpoint *agent ids* so the rAF can
/// look up live positions each frame and write `cx`/`cy` directly to the
/// DOM — that way the dot stays anchored to the line even while nodes drag
/// or the force sim is ticking. `from_x` / `from_y` are snapshots from
/// spawn time used only for the initial Dioxus mount (avoids a one-frame
/// flash at the origin before the first rAF tick).
///
/// Per-frame DOM writes bypass Dioxus entirely, so we keep the GPU-friendly
/// "no signal invalidation per frame" property of the original GPU refactor.
/// The CSS keyframe is reduced to opacity-only (compositor handles fade);
/// position interpolation moved to WASM.
#[derive(Debug, Clone, PartialEq)]
pub struct ActiveParticle {
    pub key: u64,
    pub from_id: String,
    pub to_id: String,
    pub from_x: f64,
    pub from_y: f64,
    pub color: String,
    pub spawn_at: f64,
}

/// Per-dust-mote trajectory for a single dissolution burst. Randomized once at
/// spawn; emitted as CSS custom properties so the GPU compositor animates each
/// particle independently with its own delay.
#[derive(Debug, Clone, PartialEq)]
pub struct DustSpec {
    pub dx: f64,
    pub dy: f64,
    pub delay_ms: u32,
}

/// "Telegram dust" effect when an ephemeral fork terminates. The burst owns a
/// canvas-space anchor `(x, y)`, a color, and a baked vec of dust trajectories.
#[derive(Debug, Clone, PartialEq)]
pub struct BurstSpawn {
    pub key: u64,
    pub x: f64,
    pub y: f64,
    pub color: String,
    pub spawn_at: f64,
    pub dust: Vec<DustSpec>,
}

/// Producer-side high watermark: drain message-particle queue when this is
/// exceeded by an SSE flurry.
pub const PARTICLE_CAP_HIGH: usize = 200;
/// Producer-side low watermark: drain down to this many.
pub const PARTICLE_CAP_LOW: usize = 100;

/// CSS animation duration for message particles (matches the previous
/// 50-frame-at-0.02-speed lifecycle exactly: 50 / 60 ≈ 833ms).
pub const MSG_LIFETIME_MS: f64 = 833.0;

/// CSS animation duration for the dissolution burst. 700ms ease-out for the
/// motion + a small margin for the per-particle staggered start delay.
pub const BURST_LIFETIME_MS: f64 = 900.0;

/// Particles per dissolution burst — enough density to read as a puff, not so
/// many that compositor layer count blows up if several ephemerals die at once.
pub const BURST_PARTICLE_COUNT: usize = 18;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ParticleState {
    pub particles: Vec<ActiveParticle>,
    pub bursts: Vec<BurstSpawn>,
    pub key_counter: u64,
}

impl ParticleState {
    pub fn is_empty(&self) -> bool {
        self.particles.is_empty() && self.bursts.is_empty()
    }

    pub fn next_key(&mut self) -> u64 {
        let k = self.key_counter;
        self.key_counter = self.key_counter.wrapping_add(1);
        k
    }

    /// O(1) — true if either queue's front entry is past its lifetime.
    /// Cheap pre-check so the rAF tick avoids a write unless something
    /// actually needs sweeping.
    pub fn front_expired(&self, now_ms: f64) -> bool {
        self.particles
            .first()
            .is_some_and(|p| now_ms - p.spawn_at >= MSG_LIFETIME_MS)
            || self
                .bursts
                .first()
                .is_some_and(|b| now_ms - b.spawn_at >= BURST_LIFETIME_MS)
    }

    /// Drain expired entries from both queues. Spawn order is monotonic, so
    /// position() finds the first non-expired entry and we drain everything
    /// before it.
    pub fn sweep_expired(&mut self, now_ms: f64) {
        let cutoff_p = self
            .particles
            .iter()
            .position(|p| now_ms - p.spawn_at < MSG_LIFETIME_MS)
            .unwrap_or(self.particles.len());
        if cutoff_p > 0 {
            self.particles.drain(0..cutoff_p);
        }
        let cutoff_b = self
            .bursts
            .iter()
            .position(|b| now_ms - b.spawn_at < BURST_LIFETIME_MS)
            .unwrap_or(self.bursts.len());
        if cutoff_b > 0 {
            self.bursts.drain(0..cutoff_b);
        }
    }
}

/// Randomize a dust trajectory vec for one burst. Angles are evenly distributed
/// around the circle with a small per-slot jitter so the result looks
/// organic-not-mechanical; speed picks a distance in [22, 48] user units;
/// delay staggers up to 80ms.
pub fn generate_dust(count: usize) -> Vec<DustSpec> {
    use std::f64::consts::TAU;
    let n = count.max(1) as f64;
    let mut dust = Vec::with_capacity(count);
    for slot in 0..count {
        let base_angle = (slot as f64) * TAU / n;
        let jitter = (js_sys::Math::random() - 0.5) * (TAU / n) * 0.7;
        let angle = base_angle + jitter;
        let distance = 22.0 + js_sys::Math::random() * 26.0;
        let delay_ms = (js_sys::Math::random() * 80.0) as u32;
        dust.push(DustSpec {
            dx: angle.cos() * distance,
            dy: angle.sin() * distance,
            delay_ms,
        });
    }
    dust
}
