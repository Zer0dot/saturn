use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Config {
    pub bind: SocketAddr,
    /// User store holding the `canvases` registry; handed to every child.
    pub store: PathBuf,
    /// Parent of each canvas's data root.
    pub canvas_base: PathBuf,
    pub port_base: u16,
    pub entrypoint: PathBuf,
    pub viz: PathBuf,
    pub skills: String,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let or = |name: &str, default: &str| var(name).unwrap_or_else(|| default.to_string());
        let bind = or("SUPERVISOR_BIND", "127.0.0.1:3200");
        let port_base = or("SUPERVISOR_PORT_BASE", "3300");
        Ok(Self {
            bind: bind
                .parse()
                .map_err(|_| format!("SUPERVISOR_BIND is not a socket address: {bind}"))?,
            // The default runtime's store, wherever its environment put it.
            store: var("SUPERVISOR_STORE")
                .or_else(|| var("SATURN_PATHS__USER_STORE"))
                .unwrap_or_else(|| "/data/state/user.db".to_string())
                .into(),
            canvas_base: or("SUPERVISOR_CANVAS_BASE", "/data/canvases").into(),
            port_base: port_base
                .parse()
                .map_err(|_| format!("SUPERVISOR_PORT_BASE is not a port: {port_base}"))?,
            entrypoint: or("SUPERVISOR_ENTRYPOINT", "/usr/local/bin/entrypoint.sh").into(),
            viz: or("SUPERVISOR_VIZ", "/usr/local/bin/saturn-app-server").into(),
            skills: or("SATURN_SKILLS__DIR", "/data/skills"),
        })
    }

    /// `(api, viz)` loopback ports of the canvas in port slot `ordinal`.
    pub fn ports(&self, ordinal: u32) -> Option<(u16, u16)> {
        let api = u32::from(self.port_base).checked_add(ordinal.checked_mul(2)?)?;
        Some((u16::try_from(api).ok()?, u16::try_from(api + 1).ok()?))
    }
}
