/// Message-flow particle. rAF writes `cx`/`cy` straight to the DOM via
/// looked-up live positions (bypasses Dioxus signal invalidation).
/// `from_x`/`from_y` seed only the initial mount, avoiding an origin flash.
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

/// Per-mote trajectory for a dissolution burst; randomized once at spawn,
/// emitted as CSS custom properties so the compositor animates independently.
#[derive(Debug, Clone, PartialEq)]
pub struct DustSpec {
    pub dx: f64,
    pub dy: f64,
    pub delay_ms: u32,
}

/// Dust burst when a node leaves the canvas: canvas-space anchor, color, and
/// baked dust trajectories.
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

/// CSS animation duration for message particles.
pub const MSG_LIFETIME_MS: f64 = 833.0;

/// Burst duration: 700ms motion + margin for the staggered start delays.
pub const BURST_LIFETIME_MS: f64 = 900.0;

/// Particles per burst — a puff without blowing up compositor layers.
pub const BURST_PARTICLE_COUNT: usize = 18;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ParticleState {
    pub disabled: bool,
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

    /// Queue a node-removal dust burst at a canvas position.
    pub fn spawn_burst(&mut self, x: f64, y: f64, color: String, now_ms: f64) {
        if self.disabled {
            return;
        }
        let dust = generate_dust(BURST_PARTICLE_COUNT);
        let key = self.next_key();
        self.bursts.push(BurstSpawn {
            key,
            x,
            y,
            color,
            spawn_at: now_ms,
            dust,
        });
    }

    /// O(1) pre-check: true if either queue's front entry is expired, so the
    /// rAF tick avoids a signal write unless a sweep is actually needed.
    pub fn front_expired(&self, now_ms: f64) -> bool {
        self.particles
            .first()
            .is_some_and(|p| now_ms - p.spawn_at >= MSG_LIFETIME_MS)
            || self
                .bursts
                .first()
                .is_some_and(|b| now_ms - b.spawn_at >= BURST_LIFETIME_MS)
    }

    /// Drain expired entries; spawn order is monotonic so everything before
    /// the first non-expired entry drains.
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

/// Randomize dust trajectories: even angles + per-slot jitter, distance in
/// [22, 48] user units, delay staggered up to 80ms.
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
