use std::io::Read;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use pb_host::device::{DeviceEvent, PocketBook, ShowOpts, UpdateMode};
use pb_host::render::{Dither, Fit, RenderOpts, Rotate};
use pb_host::{discover, manager::Manager, server, sim};

#[derive(Parser)]
#[command(name = "pb", version, about = "Use a PocketBook as a screen you control from this machine")]
struct Cli {
    /// Device address (`ip` or `ip:port`). Discovered automatically if omitted.
    #[arg(long, short, global = true, env = "PB_DEVICE")]
    device: Option<String>,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List agents broadcasting on the local network.
    Discover {
        #[arg(long, default_value_t = 4)]
        timeout: u64,
    },
    /// Print device information.
    Info,
    /// Show an image file (or `-` for stdin) on the device.
    Show(ShowArgs),
    /// Clear the screen to white.
    Clear {
        #[arg(long, value_enum, default_value_t = UpdateMode::Full)]
        update: UpdateMode,
    },
    /// Re-refresh the panel (e.g. a full refresh to remove ghosting).
    Refresh {
        #[arg(long, value_enum, default_value_t = UpdateMode::Full)]
        update: UpdateMode,
    },
    /// Set screen orientation (0 portrait, 1 landscape 270°, 2 landscape 90°, 3 portrait 180°).
    Rotate { orientation: u8 },
    /// Print touch and key events from the device.
    Watch,
    /// Measure round-trip latency.
    Ping {
        #[arg(long, default_value_t = 5)]
        count: u32,
    },
    /// Close the agent app on the device.
    Quit,
    /// Run the web UI.
    Serve {
        #[arg(long, default_value = "127.0.0.1:8980")]
        listen: SocketAddr,
        /// Start an in-process simulated device instead of using real hardware.
        #[arg(long)]
        sim: bool,
        /// Where the simulator writes screen.png.
        #[arg(long, default_value = "sim-out")]
        sim_out: PathBuf,
    },
    /// Run a simulated device (writes received frames to <out>/screen.png).
    Sim {
        #[arg(long, default_value = "127.0.0.1:8970")]
        listen: SocketAddr,
        #[arg(long, default_value_t = 825)]
        width: u16,
        #[arg(long, default_value_t = 1200)]
        height: u16,
        #[arg(long, default_value = "sim-out")]
        out: PathBuf,
    },
}

#[derive(Args)]
struct ShowArgs {
    /// Image path, or `-` to read from stdin.
    file: String,
    #[arg(long, value_enum, default_value_t = Fit::Contain)]
    fit: Fit,
    #[arg(long, value_enum, default_value_t = Rotate::Auto)]
    rotate: Rotate,
    #[arg(long, value_enum, default_value_t = Dither::Floyd)]
    dither: Dither,
    /// Gray levels: 16, 4 or 2.
    #[arg(long, default_value_t = 16)]
    levels: u8,
    #[arg(long, value_enum, default_value_t = UpdateMode::Full)]
    update: UpdateMode,
    #[arg(long, default_value_t = 1.0)]
    gamma: f32,
    #[arg(long, default_value_t = 1.0)]
    contrast: f32,
    #[arg(long, default_value_t = 0.0, allow_hyphen_values = true)]
    brightness: f32,
    #[arg(long)]
    invert: bool,
    /// Letterbox color 0-255.
    #[arg(long, default_value_t = 255)]
    background: u8,
    /// Send only the area that changed since the last image (with --update partial/fast/a2).
    #[arg(long)]
    diff: bool,
    /// Also save the rendered e-ink image to this PNG.
    #[arg(long)]
    save: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();
    let connect = || async {
        let addr = discover::resolve(cli.device.as_deref(), Duration::from_secs(5)).await?;
        PocketBook::connect(addr).await
    };

    match cli.cmd {
        Cmd::Discover { timeout } => {
            let found = discover::discover(Duration::from_secs(timeout), false).await?;
            if found.is_empty() {
                println!("no agents found");
            }
            for f in found {
                println!("{}\t{}", f.addr, f.model);
            }
        }
        Cmd::Info => {
            let pb = connect().await?;
            let i = pb.info();
            println!("address      {}", pb.addr());
            println!("model        {}", i.model);
            println!("firmware     {}", i.firmware);
            println!("agent        {}", i.agent_version);
            println!("screen       {}x{} @ {} dpi, {} bpp", i.width, i.height, i.dpi, i.depth);
            println!("orientation  {}", i.orientation);
            if i.battery <= 100 {
                println!("battery      {}%", i.battery);
            }
        }
        Cmd::Show(a) => {
            let img = if a.file == "-" {
                let mut buf = Vec::new();
                std::io::stdin().read_to_end(&mut buf)?;
                image::load_from_memory(&buf).context("decoding image from stdin")?
            } else {
                image::open(&a.file).with_context(|| format!("opening {}", a.file))?
            };
            let opts = ShowOpts {
                render: RenderOpts {
                    fit: a.fit,
                    rotate: a.rotate,
                    dither: a.dither,
                    levels: a.levels,
                    gamma: a.gamma,
                    contrast: a.contrast,
                    brightness: a.brightness,
                    invert: a.invert,
                    background: a.background,
                },
                update: a.update,
                no_diff: !a.diff,
            };
            let pb = connect().await?;
            let t0 = std::time::Instant::now();
            let rendered = pb.show_image(&img, &opts).await?;
            println!("shown in {:?}", t0.elapsed());
            if let Some(path) = a.save {
                rendered.save(&path)?;
                println!("saved preview to {}", path.display());
            }
        }
        Cmd::Clear { update } => connect().await?.clear(update).await?,
        Cmd::Refresh { update } => connect().await?.refresh(update).await?,
        Cmd::Rotate { orientation } => {
            let pb = connect().await?;
            pb.set_orientation(orientation).await?;
            let (w, h) = pb.size();
            println!("orientation {orientation}: {w}x{h}");
        }
        Cmd::Watch => {
            let pb = connect().await?;
            println!("watching {} — touch the screen or press keys (Ctrl-C to stop)", pb.addr());
            let mut sub = pb.subscribe();
            loop {
                match sub.recv().await {
                    Ok(DeviceEvent::Disconnected) | Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    Ok(ev @ (DeviceEvent::Touch { .. } | DeviceEvent::Key { .. } | DeviceEvent::Log { .. } | DeviceEvent::Info(_))) => {
                        println!("{}", serde_json::to_string(&ev)?)
                    }
                    _ => {}
                }
            }
        }
        Cmd::Ping { count } => {
            let pb = connect().await?;
            for _ in 0..count {
                println!("rtt {:?}", pb.ping().await?);
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        }
        Cmd::Quit => connect().await?.quit().await?,
        Cmd::Serve { listen, sim: use_sim, sim_out } => {
            let target = if use_sim {
                let cfg = sim::SimConfig {
                    bind: "127.0.0.1:0".parse()?,
                    width: 825,
                    height: 1200,
                    out: Some(sim_out),
                    beacon: false,
                };
                let listener = std::net::TcpListener::bind(cfg.bind)?;
                let addr = listener.local_addr()?;
                drop(listener);
                let cfg = sim::SimConfig { bind: addr, ..cfg };
                tokio::spawn(async move {
                    if let Err(e) = sim::run(cfg).await {
                        tracing::error!("simulator failed: {e:#}");
                    }
                });
                Some(addr.to_string())
            } else {
                cli.device.clone()
            };
            let mgr = Manager::new(target);
            tokio::spawn(mgr.clone().run());
            server::serve(mgr, listen).await?;
        }
        Cmd::Sim { listen, width, height, out } => {
            sim::run(sim::SimConfig { bind: listen, width, height, out: Some(out), beacon: true }).await?;
        }
    }
    Ok(())
}
