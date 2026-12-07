pub mod agent;
pub mod capability_domain;
pub mod config;
pub mod control;
pub mod error;
pub mod http;
pub mod policy;
pub mod room;
pub mod scheduler;
pub mod store;
pub mod util;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use agent::catalog::resolve_default_models_dev_url;
use anyhow::{Context, Result};
use tokio::net::TcpListener;
use tracing::info;

pub use control::ControlPlane;
pub use http::build_router;
use room::{RoomRuntime, RoomRuntimeConfig, RoomRuntimeHandle};
use scheduler::{Scheduler, SchedulerHandle};

#[derive(Debug, Clone)]
pub struct ServerOptions {
    pub db_path: PathBuf,
    pub listen_addr: SocketAddr,
    pub foreground_wait_budget: Duration,
    pub models_dev_url: Option<String>,
}

impl ServerOptions {
    pub fn new(db_path: PathBuf, listen_addr: SocketAddr) -> Self {
        Self {
            db_path,
            listen_addr,
            foreground_wait_budget: Duration::from_secs(10),
            models_dev_url: resolve_default_models_dev_url(),
        }
    }

    pub fn with_models_dev_url(mut self, url: Option<String>) -> Self {
        self.models_dev_url = url;
        self
    }
}

pub struct StartedServer {
    pub addr: SocketAddr,
    pub bootstrap_admin_token: Option<String>,
    pub control: ControlPlane,
    listener: TcpListener,
    runtime: RoomRuntimeHandle,
    scheduler: SchedulerHandle,
}

impl StartedServer {
    pub async fn run(self) -> Result<()> {
        self.run_with_shutdown(std::future::pending()).await
    }

    pub async fn run_with_shutdown<F>(self, shutdown: F) -> Result<()>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let _runtime = self.runtime;
        let _scheduler = self.scheduler;
        let router = build_router(self.control);
        axum::serve(self.listener, router)
            .with_graceful_shutdown(shutdown)
            .await
            .context("http server error")?;
        Ok(())
    }
}

pub async fn start_server(options: ServerOptions) -> Result<StartedServer> {
    let (control, bootstrap_admin_token) =
        ControlPlane::open(&options.db_path, &options.listen_addr.to_string())
            .map_err(|err| anyhow::anyhow!("failed to open fathom control plane: {err}"))?;
    let control = control.with_models_dev_url(options.models_dev_url);

    let bind_addr: SocketAddr = control
        .snapshot()
        .payload
        .boot
        .listen_addr
        .parse()
        .context("invalid boot.listen_addr in active config snapshot")?;

    let listener = TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("failed to bind listener on {bind_addr}"))?;
    let addr = listener.local_addr()?;

    control
        .promote_active_if_pending()
        .map_err(|err| anyhow::anyhow!("failed to promote active generation: {err}"))?;

    let runtime = RoomRuntime::start(
        control.clone(),
        RoomRuntimeConfig {
            foreground_wait_budget: options.foreground_wait_budget,
        },
    )
    .map_err(|err| anyhow::anyhow!("failed to start room runtime: {err}"))?;

    let scheduler = Scheduler::start(control.clone())
        .map_err(|err| anyhow::anyhow!("failed to start scheduler: {err}"))?;

    info!(%addr, gen_id = control.snapshot().gen_id, "fathom v2 server listening");

    Ok(StartedServer {
        addr,
        bootstrap_admin_token,
        control,
        listener,
        runtime,
        scheduler,
    })
}

pub async fn serve(options: ServerOptions) -> Result<()> {
    let started = start_server(options).await?;
    if let Some(token) = &started.bootstrap_admin_token {
        println!("Bootstrap admin token (save now, shown once): {token}");
    }
    started.run().await
}
