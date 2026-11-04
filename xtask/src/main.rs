//! Developer tasks, all in Rust:
//!
//! ```text
//! cargo xtask agent [--sdk 6.5|6.8|6.10|5.19] [--debug]   build target/pbscreen.app
//! cargo xtask deploy [--volume /Volumes/PB970]            copy it to the mounted device
//! cargo xtask log [--volume …]                            print the agent log from the device
//! cargo xtask probe [--volume …]                          install the USB-network probe app
//! cargo xtask execstack <elf>                             mark an ELF as needing an executable stack
//! ```

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};

const TARGET: &str = "armv7-unknown-linux-gnueabi";
/// glibc of PocketBook B288 firmware.
const GLIBC: &str = "2.23";
const APP_NAME: &str = "pbscreen.app";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| -> Option<String> {
        args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
    };
    let has = |name: &str| args.iter().any(|a| a == name);
    match args.first().map(String::as_str) {
        Some("agent") => build_agent(&flag("--sdk").unwrap_or_else(|| "6.5".into()), has("--debug")),
        Some("deploy") => deploy(flag("--volume")),
        Some("log") => show_log(flag("--volume")),
        Some("probe") => install_probe(flag("--volume")),
        Some("execstack") => {
            let f = args.get(1).context("usage: cargo xtask execstack <elf>")?;
            set_execstack(Path::new(f))
        }
        _ => {
            eprintln!("usage: cargo xtask <agent|deploy|log|probe|execstack> [options]");
            std::process::exit(2);
        }
    }
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

fn build_agent(sdk: &str, debug: bool) -> Result<()> {
    let feature = format!("sdk-{}", sdk.replace('.', "-"));
    let profile = if debug { "debug" } else { "release" };
    let mut cmd = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
    cmd.current_dir(root()).args([
        "zigbuild",
        "-p",
        "pb-agent",
        "--target",
        &format!("{TARGET}.{GLIBC}"),
        "--no-default-features",
        "--features",
        &feature,
    ]);
    if !debug {
        cmd.arg("--release");
    }
    println!("building agent (InkView SDK {sdk}, glibc {GLIBC}, {profile})");
    let status = cmd.status().context(
        "running cargo zigbuild — install with `brew install zig && cargo install cargo-zigbuild \
         && rustup target add armv7-unknown-linux-gnueabi`",
    )?;
    if !status.success() {
        bail!("agent build failed");
    }
    let bin = root().join("target").join(TARGET).join(profile).join("pbscreen");
    set_execstack(&bin)?;
    let out = root().join("target").join(APP_NAME);
    std::fs::copy(&bin, &out)?;
    let size = std::fs::metadata(&out)?.len();
    println!("built {} ({} KiB)", out.display(), size / 1024);
    Ok(())
}

/// Set PF_X on the PT_GNU_STACK program header of a 32-bit little-endian ELF.
///
/// libinkview requires an executable stack; marking the main binary avoids
/// `dlopen` failing with "cannot enable executable stack". (Zig's linker
/// doesn't support `-z execstack`, so we patch the header after linking.)
fn set_execstack(path: &Path) -> Result<()> {
    const PT_GNU_STACK: u32 = 0x6474_e551;
    const PF_X: u32 = 1;
    let mut elf = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    if elf.len() < 52 || &elf[0..4] != b"\x7fELF" || elf[4] != 1 || elf[5] != 1 {
        bail!("{} is not a 32-bit little-endian ELF", path.display());
    }
    let u16_at = |b: &[u8], o: usize| u16::from_le_bytes([b[o], b[o + 1]]) as usize;
    let u32_at = |b: &[u8], o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
    let phoff = u32_at(&elf, 0x1c) as usize;
    let phentsize = u16_at(&elf, 0x2a);
    let phnum = u16_at(&elf, 0x2c);
    for i in 0..phnum {
        let ph = phoff + i * phentsize;
        if u32_at(&elf, ph) == PT_GNU_STACK {
            let flags = u32_at(&elf, ph + 24);
            if flags & PF_X == 0 {
                elf[ph + 24..ph + 28].copy_from_slice(&(flags | PF_X).to_le_bytes());
                std::fs::write(path, &elf)?;
            }
            println!("execstack set on {}", path.display());
            return Ok(());
        }
    }
    bail!("no PT_GNU_STACK header in {}", path.display())
}

/// Places where removable volumes get mounted on this OS.
fn mount_candidates() -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if cfg!(target_os = "macos") {
        roots.push("/Volumes".into());
    } else if cfg!(windows) {
        // Drive letters: D:\ .. Z:\ are the volumes themselves.
        return (b'D'..=b'Z')
            .map(|c| PathBuf::from(format!("{}:\\", c as char)))
            .filter(|p| p.exists())
            .collect();
    } else {
        let user = std::env::var("USER").unwrap_or_default();
        roots.push(format!("/run/media/{user}").into());
        roots.push(format!("/media/{user}").into());
        roots.push("/media".into());
        roots.push("/mnt".into());
    }
    roots
        .iter()
        .filter_map(|r| std::fs::read_dir(r).ok())
        .flat_map(|rd| rd.flatten().map(|e| e.path()))
        .collect()
}

/// Find the mounted PocketBook: a removable volume with an `applications` dir.
fn find_volume(explicit: Option<String>) -> Result<PathBuf> {
    if let Some(v) = explicit {
        return Ok(PathBuf::from(v));
    }
    let mut found: Vec<PathBuf> = mount_candidates()
        .into_iter()
        // Skip symlinks (macOS "/Volumes/Macintosh HD" → "/"; its case-insensitive
        // /Applications and /System would otherwise match).
        .filter(|p| !std::fs::symlink_metadata(p).map(|m| m.file_type().is_symlink()).unwrap_or(true))
        .filter(|p| {
            p.join("applications").is_dir()
                && (p.join("system").join("config").join("global.cfg").is_file() || is_pocketbook_name(p))
        })
        .collect();
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => bail!(
            "no PocketBook volume found. Connect the device over USB and choose \
             \"PC link\" (file transfer) on its screen, or pass --volume <path>"
        ),
        _ => bail!("several candidate volumes {found:?}; pass --volume <path>"),
    }
}

fn is_pocketbook_name(p: &Path) -> bool {
    let n = p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_uppercase();
    n.starts_with("PB") || n.contains("POCKETBOOK")
}

fn copy_to_device(src: &Path, vol: &Path, name: &str) -> Result<()> {
    let apps = vol.join("applications");
    let dst = apps.join(name);
    std::fs::copy(src, &dst).with_context(|| format!("copying to {}", dst.display()))?;
    // macOS litters FAT volumes with AppleDouble files that show up as broken apps.
    let _ = std::fs::remove_file(apps.join(format!("._{name}")));
    if cfg!(target_os = "macos") {
        let _ = Command::new("dot_clean").arg("-m").arg(&apps).status();
    }
    if cfg!(unix) {
        let _ = Command::new("sync").status();
    }
    println!("copied {} -> {}", src.display(), dst.display());
    Ok(())
}

fn deploy(volume: Option<String>) -> Result<()> {
    let app = root().join("target").join(APP_NAME);
    if !app.exists() {
        bail!("{} not found; run `cargo xtask agent` first", app.display());
    }
    let vol = find_volume(volume)?;
    copy_to_device(&app, &vol, APP_NAME)?;
    println!(
        "\nNext: safely eject \"{}\", unplug or choose \"Charge\" on the device, \
         then open Applications → pbscreen.",
        vol.display()
    );
    Ok(())
}

fn show_log(volume: Option<String>) -> Result<()> {
    let vol = find_volume(volume)?;
    for name in ["pbscreen.log", "pbscreen-diag.log", "usbnet-probe.log"] {
        let p = vol.join("applications").join(name);
        if let Ok(s) = std::fs::read_to_string(&p) {
            println!("==> {} <==\n{s}", p.display());
        }
    }
    Ok(())
}

fn install_probe(volume: Option<String>) -> Result<()> {
    let vol = find_volume(volume)?;
    let src = root().join("scripts").join("usbnet-probe.sh");
    copy_to_device(&src, &vol, "usbnet-probe.app")?;
    println!("Run Applications → usbnet-probe on the device, reconnect USB, then `cargo xtask log`.");
    Ok(())
}
