#[derive(Debug, Clone, PartialEq)]
pub struct ActiveParticle {
    pub from_id: String,
    pub to_id: String,
    pub progress: f64,    // 0.0 to 1.0
    pub speed: f64,       // progress per frame
    pub color: String,
}

impl ActiveParticle {
    pub fn new(from_id: String, to_id: String, color: String) -> Self {
        Self {
            from_id,
            to_id,
            progress: 0.0,
            speed: 0.02,
            color,
        }
    }

    /// Advance the particle. Returns true if still alive.
    pub fn tick(&mut self) -> bool {
        self.progress += self.speed;
        self.progress < 1.0
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ParticleState {
    pub particles: Vec<ActiveParticle>,
}
