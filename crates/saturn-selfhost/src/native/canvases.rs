//! Share the image's router and registry but keep native children in the
//! launcher's routing lifecycle. VM namespace and volume custody stay with the VM.

use super::*;
use saturn_supervisor::{
    canvas::{restart_delay, Canvas, State},
    registry,
    router::{self, Routes},
};
use std::collections::HashMap;
use std::net::TcpListener;
use tokio::sync::watch;

pub(super) fn listener(excluded: &[u16]) -> Result<TcpListener> {
    loop {
        let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        if !excluded.contains(&socket.local_addr()?.port()) {
            return Ok(socket);
        }
    }
}

pub(super) fn child_plan(parent: &Plan, id: &str, api: u16, viz: u16) -> Result<Plan> {
    anyhow::ensure!(
        registry::valid_id(id) && id != registry::DEFAULT_ID,
        "invalid child canvas"
    );
    // The default config protects all canvases' state and logs, not agent files.
    let state = parent.cwd.join("state");
    let root = state.join("canvases").join(id);
    let files = Layout {
        root: parent.cwd.join("canvases").join(id),
    };
    let logs = parent.cwd.join("logs/canvases").join(id);
    let workspace = files.workspace();
    for path in [
        &root,
        &logs,
        &files.uploads(),
        &workspace.join("agents"),
        &workspace.join("shared"),
    ] {
        fs::create_dir_all(path)?;
    }
    crate::fsutil::write_private_atomic(
        &root.join("saturn.toml"),
        &fs::read(parent.cwd.join("saturn.toml"))?,
    )?;
    let mut runtime = parent.children.last().context("missing runtime")?.clone();
    let (handoff, _) = runtime
        .secrets
        .as_mut()
        .context("missing runtime handoff")?;
    handoff.set_file_name(format!("canvas-{id}.env"));
    let viz_db = files.path(root.join("viz.db"))?;
    let ws = files.path(workspace)?;
    runtime.env.extend(
        [
            (
                "SATURN_SELFHOST__SECRETS_FILE",
                files.path(handoff.clone())?,
            ),
            (
                "SATURN_PATHS__USER_STORE",
                files.path(state.join("user.db"))?,
            ),
            ("SATURN_PATHS__CANVAS_ID", id.to_string()),
            ("SATURN_API__PORT", api.to_string()),
            ("SATURN_API__PATH_PREFIX", format!("/c/{id}")),
            ("SATURN_DATABASE__PATH", files.path(root.join("saturn.db"))?),
            ("SATURN_DATABASE__VIZ_PATH", viz_db.clone()),
            ("SATURN_LOGGING__DIR", files.path(logs)?),
            ("SATURN_UPLOADS__DIR", files.path(files.uploads())?),
            ("SATURN_WORKSPACE__ROOT", ws.clone()),
            ("SATURN_TOOLS__BASH__WORKING_DIR", ws),
        ]
        .map(|(k, v)| (k.into(), v)),
    );
    let mut server = parent.children[0].clone();
    server
        .env
        .push(("VIZ_SERVER_BIND".into(), format!("127.0.0.1:{viz}")));
    server.env.push((
        "VIZ_RUNTIME_API".into(),
        format!("http://127.0.0.1:{api}/c/{id}/api/v1"),
    ));
    server.env.push(("VIZ_DB_PATH".into(), viz_db));
    Ok(Plan {
        cwd: root,
        log: parent.log.clone(),
        children: vec![runtime, server],
    })
}

struct Life {
    kids: Vec<(usize, Child)>,
    session: Option<PathBuf>,
    stop: watch::Sender<bool>,
    plan: Plan,
    viz: Option<TcpListener>,
    probe: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Life {
    fn drop(&mut self) {
        self.stop.send_replace(true);
        if let Some(task) = self.probe.take() {
            task.abort();
        }
        if let Some(path) = &self.session {
            session::drain(&self.kids[0].1, path);
        }
        stop_children(&mut self.kids);
        if let Some((path, _)) = &self.plan.children[0].secrets {
            let _ = fs::remove_file(path);
        }
    }
}

impl Life {
    fn launch(
        &mut self,
        routes: &Routes,
        id: &str,
        socket: TcpListener,
        path: String,
    ) -> Result<()> {
        let port = socket.local_addr()?.port();
        let i = self.kids.len();
        let child = registry::launch(&routes.store, id, || {
            drop(socket);
            let launch = &self.plan.children[i];
            if let Some((path, _)) = &launch.secrets {
                let cmd = prepare(&self.plan, launch).map_err(std::io::Error::other)?;
                let (child, record) = session::launch(cmd, path.parent().unwrap(), id)
                    .map_err(std::io::Error::other)?;
                self.session = Some(record);
                Ok(child)
            } else {
                spawn(&self.plan, launch).map_err(std::io::Error::other)
            }
        })
        .map_err(anyhow::Error::msg)?
        .context("canvas no longer registered")?;
        self.kids.push((i, child));
        let http = routes.client.clone();
        self.probe = Some(tokio::spawn(async move {
            while !http.healthy(port, &path).await {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }));
        Ok(())
    }

    fn advance(&mut self, routes: &Routes, id: &str) -> Result<()> {
        if !self.probe.as_ref().is_some_and(|probe| probe.is_finished()) {
            return Ok(());
        }
        use futures_util::FutureExt;
        self.probe
            .take()
            .unwrap()
            .now_or_never()
            .context("health check incomplete")??;
        // The runtime may replace viz.db while applying a staged import.
        if let Some(viz) = self.viz.take() {
            self.launch(routes, id, viz, "/health".into())?;
        } else if let Some(c) = routes.table.write().unwrap().get_mut(id) {
            c.state = State::Ready;
        }
        Ok(())
    }
}

fn start(parent: &Plan, routes: &Routes, id: &str, restarts: u32) -> Result<Life> {
    let used: Vec<_> = routes
        .table
        .read()
        .unwrap()
        .values()
        .flat_map(|c| [c.api_port, c.viz_port])
        .collect();
    let api = listener(&used)?;
    let viz = listener(&used)?;
    let (api_port, viz_port) = (api.local_addr()?.port(), viz.local_addr()?.port());
    let plan = child_plan(parent, id, api_port, viz_port)?;
    let (stop, stopped) = watch::channel(false);
    let mut life = Life {
        kids: Vec::new(),
        session: None,
        stop,
        plan,
        viz: Some(viz),
        probe: None,
    };
    life.launch(routes, id, api, format!("/c/{id}/health"))?;
    let canvas = Canvas {
        api_port,
        viz_port,
        state: State::Starting,
        restarts,
        stopped,
        forwarding: Default::default(),
    };
    routes.table.write().unwrap().insert(id.into(), canvas);
    Ok(life)
}

#[derive(Default)]
struct Slot {
    life: Option<Life>,
    exits: usize,
    retry: Option<Instant>,
}

impl Slot {
    fn backoff(&mut self) {
        self.exits += 1;
        self.retry = Some(Instant::now() + restart_delay(self.exits).1);
    }

    fn tick(&mut self, id: &str, plan: &Plan, routes: &Routes) -> Result<()> {
        if let Some(life) = &mut self.life {
            let mut exited = None;
            for (i, child) in &mut life.kids {
                if let Some(status) = saturn_supervisor::canvas::child_exit(child.id() as i32)? {
                    exited = Some((*i, status));
                    break;
                }
            }
            let restart = match exited {
                Some((0, status)) if status == IMPORT_RESTART_CODE => true,
                Some((_, status)) => {
                    eprintln!("[native] canvas {id} exited ({status})");
                    false
                }
                None => match life.advance(routes, id) {
                    Ok(()) => return Ok(()),
                    Err(error) => {
                        eprintln!("[native] cannot bring up canvas {id}: {error:#}");
                        false
                    }
                },
            };
            self.life = None;
            if !restart {
                self.backoff();
            }
        }
        if self.retry.is_some_and(|t| Instant::now() < t) {
            return Ok(());
        }
        match start(plan, routes, id, self.exits as u32) {
            Ok(life) => self.life = Some(life),
            Err(error) => {
                eprintln!("[native] cannot start canvas {id}: {error:#}");
                self.backoff();
            }
        }
        Ok(())
    }
}

pub(super) fn run(plan: &Plan, listener: TcpListener) -> Result<i32> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let _entered = runtime.enter();
    listener.set_nonblocking(true)?;
    let routes = Routes {
        table: Default::default(),
        client: Default::default(),
        store: plan.cwd.join("state/user.db"),
    };
    let server = tokio::spawn(router::serve(
        tokio::net::TcpListener::from_std(listener)?,
        routes.clone(),
    ));
    let mut slots = HashMap::<String, Slot>::new();
    let mut next = Instant::now();
    supervise_with(plan, || {
        anyhow::ensure!(!server.is_finished(), "native canvas router stopped");
        let now = Instant::now();
        if now >= next {
            next = now + Duration::from_secs(1);
            match registry::registered(&routes.store) {
                Ok(entries) => {
                    slots.retain(|id, _| {
                        let active = entries.iter().any(|e| e.id == *id);
                        if !active {
                            routes.table.write().unwrap().remove(id);
                        }
                        active
                    });
                    for entry in entries {
                        slots.entry(entry.id).or_default();
                    }
                }
                Err(error) => eprintln!("[native] cannot read canvas registry: {error}"),
            }
        }
        for (id, slot) in &mut slots {
            slot.tick(id, plan, &routes)?;
        }
        Ok(())
    })
}
