//! Host side of the PocketBook screen: show arbitrary images on a PocketBook
//! running the `pbscreen` agent.
//!
//! ```no_run
//! # async fn demo() -> anyhow::Result<()> {
//! use pb_host::{discover, PocketBook, ShowOpts};
//! let addr = discover::resolve(None, std::time::Duration::from_secs(5)).await?;
//! let pb = PocketBook::connect(addr).await?;
//! let img = image::open("photo.jpg")?;
//! pb.show_image(&img, &ShowOpts::default()).await?;
//! # Ok(()) }
//! ```

pub mod device;
pub mod discover;
pub mod manager;
pub mod render;
pub mod server;
pub mod sim;

pub use device::{DeviceEvent, PocketBook, ShowOpts, UpdateMode};
pub use render::{Dither, Fit, RenderOpts, Rotate};
