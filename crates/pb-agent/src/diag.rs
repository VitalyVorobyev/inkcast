//! Read-only system diagnostics written to `<app dir>/pbscreen-diag.log` on start.
//!
//! Answers: can this kernel act as a USB network gadget (CDC-ECM / RNDIS),
//! which USB controller is there, and do we have (or can we get) root?

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};

/// 0 = not started, 1 = running, 2 = done. Shown on the status screen.
pub static STATE: AtomicU8 = AtomicU8::new(0);

fn out_path() -> PathBuf {
    crate::log::log_path().with_file_name("pbscreen-diag.log")
}

/// Persist what we have so far, so an early exit still leaves results.
fn save(out: &str) {
    let _ = fs::write(out_path(), out);
}

const GADGET_MODULES: &[&str] = &[
    "g_ether", "g_cdc", "g_multi", "g_serial", "g_mass_storage", "g_file_storage", "usb_f_ecm",
    "usb_f_eem", "usb_f_ncm", "usb_f_rndis", "usb_f_mass_storage", "u_ether", "libcomposite",
];

pub fn run() {
    STATE.store(1, Ordering::Relaxed);
    let mut out = String::new();
    collect(&mut out);
    let path = out_path();
    match fs::write(&path, &out) {
        Ok(()) => crate::log!("diagnostics written to {}", path.display()),
        Err(e) => crate::log!("diagnostics: cannot write {}: {e}", path.display()),
    }
    STATE.store(2, Ordering::Relaxed);
}

fn section(out: &mut String, title: &str) {
    save(out);
    crate::log!("diagnostics: {title}");
    let _ = writeln!(out, "\n=== {title} ===");
}

fn cat(out: &mut String, path: &str) {
    match fs::read_to_string(path) {
        Ok(s) => {
            let _ = writeln!(out, "-- {path}:\n{}", s.trim_end());
        }
        Err(e) => {
            let _ = writeln!(out, "-- {path}: <{e}>");
        }
    }
}

fn ls(out: &mut String, path: &str, filter: Option<&[&str]>) {
    match fs::read_dir(path) {
        Ok(rd) => {
            let mut names: Vec<String> = rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
            names.sort();
            if let Some(f) = filter {
                names.retain(|n| {
                    let l = n.to_ascii_lowercase();
                    f.iter().any(|k| l.contains(k))
                });
            }
            let _ = writeln!(out, "-- ls {path}: {}", names.join(" "));
        }
        Err(e) => {
            let _ = writeln!(out, "-- ls {path}: <{e}>");
        }
    }
}

fn grep_lines(out: &mut String, label: &str, text: &str, keys: &[&str]) {
    let hits: Vec<&str> = text.lines().filter(|l| keys.iter().any(|k| l.contains(k))).collect();
    let _ = writeln!(out, "-- {label}: {} matching lines", hits.len());
    for h in hits {
        let _ = writeln!(out, "   {h}");
    }
}

/// Recursively find files whose name matches `pred`, bounded in depth and count.
fn find(dir: &Path, depth: usize, pred: &dyn Fn(&str) -> bool, hits: &mut Vec<String>) {
    if depth == 0 || hits.len() > 200 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        if ft.is_dir() {
            find(&p, depth - 1, pred, hits);
        } else if pred(&name) {
            hits.push(p.display().to_string());
        }
    }
}

fn stat(out: &mut String, path: &str) {
    use std::os::unix::fs::MetadataExt;
    match fs::symlink_metadata(path) {
        Ok(m) => {
            let target = fs::read_link(path).map(|t| format!(" -> {}", t.display())).unwrap_or_default();
            let _ = writeln!(out, "stat {path}: mode {:o} uid {} gid {} size {}{target}", m.mode(), m.uid(), m.gid(), m.size());
        }
        Err(e) => {
            let _ = writeln!(out, "stat {path}: <{e}>");
        }
    }
}

/// Files (< 2 MiB) whose contents contain `needle`.
fn grep_files(dir: &Path, depth: usize, needle: &[u8], hits: &mut Vec<String>) {
    if depth == 0 || hits.len() > 100 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        let p = e.path();
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            grep_files(&p, depth - 1, needle, hits);
        } else if e.metadata().map(|m| m.len() < 2 << 20).unwrap_or(false) {
            if let Ok(data) = fs::read(&p) {
                if data.windows(needle.len()).any(|w| w == needle) {
                    hits.push(p.display().to_string());
                }
            }
        }
    }
}

fn gunzip(data: &[u8]) -> Option<Vec<u8>> {
    // Minimal gzip header parse (RFC 1952), then raw inflate.
    if data.len() < 18 || data[0] != 0x1f || data[1] != 0x8b || data[2] != 8 {
        return None;
    }
    let flags = data[3];
    let mut i = 10;
    if flags & 0x04 != 0 {
        let xlen = u16::from_le_bytes([data[i], data[i + 1]]) as usize;
        i += 2 + xlen;
    }
    for bit in [0x08, 0x10] {
        if flags & bit != 0 {
            while i < data.len() && data[i] != 0 {
                i += 1;
            }
            i += 1;
        }
    }
    if flags & 0x02 != 0 {
        i += 2;
    }
    miniz_oxide::inflate::decompress_to_vec_with_limit(data.get(i..)?, 64 << 20).ok()
}

fn collect(out: &mut String) {
    section(out, "identity");
    unsafe {
        let mut u: libc::utsname = std::mem::zeroed();
        if libc::uname(&mut u) == 0 {
            let f = |a: &[libc::c_char]| std::ffi::CStr::from_ptr(a.as_ptr()).to_string_lossy().into_owned();
            let _ = writeln!(out, "uname: {} {} {} {}", f(&u.sysname), f(&u.release), f(&u.version), f(&u.machine));
        }
        let _ = writeln!(out, "uid={} euid={} gid={}", libc::getuid(), libc::geteuid(), libc::getgid());
    }
    cat(out, "/proc/version");
    if let Ok(cpu) = fs::read_to_string("/proc/cpuinfo") {
        grep_lines(out, "/proc/cpuinfo", &cpu, &["Hardware", "model name", "Revision", "Processor"]);
    }
    for p in ["/mnt/secure/su", "/bin/su", "/usr/bin/su", "/mnt/secure/runonce", "/mnt/secure/bin"] {
        let _ = writeln!(out, "exists {p}: {}", Path::new(p).exists());
    }
    if let Ok(exe) = std::env::current_exe() {
        let _ = writeln!(out, "exe: {}", exe.display());
    }

    section(out, "usb device controller (UDC)");
    ls(out, "/sys/class/udc", None);
    if let Ok(rd) = fs::read_dir("/sys/class/udc") {
        for e in rd.flatten() {
            for attr in ["state", "function", "current_speed", "maximum_speed", "is_otg"] {
                let p = e.path().join(attr);
                if let Ok(v) = fs::read_to_string(&p) {
                    let _ = writeln!(out, "{}: {}", p.display(), v.trim());
                }
            }
        }
    }
    ls(out, "/sys/class/android_usb", None);
    cat(out, "/sys/class/android_usb/android0/functions");
    cat(out, "/sys/class/android_usb/android0/enable");
    ls(out, "/sys/bus/platform/drivers", Some(&["usb", "otg", "udc", "musb", "sunxi", "gadget", "ehci", "ohci"]));
    ls(out, "/sys/bus/platform/devices", Some(&["usb", "otg", "udc", "musb"]));

    section(out, "gadget framework");
    if let Ok(fsys) = fs::read_to_string("/proc/filesystems") {
        grep_lines(out, "/proc/filesystems", &fsys, &["configfs", "functionfs"]);
    }
    if let Ok(m) = fs::read_to_string("/proc/mounts") {
        let _ = writeln!(out, "-- /proc/mounts:\n{}", m.trim_end());
    }
    ls(out, "/sys/kernel/config", None);
    ls(out, "/sys/kernel/config/usb_gadget", None);
    cat(out, "/proc/modules");
    ls(out, "/sys/module", Some(&["usb", "gadget", "ether", "ecm", "rndis", "mass", "storage", "otg", "composite", "musb", "sunxi"]));
    match fs::read("/proc/config.gz").ok().and_then(|d| gunzip(&d)) {
        Some(cfg) => grep_lines(
            out,
            "/proc/config.gz",
            &String::from_utf8_lossy(&cfg),
            &["USB_GADGET", "USB_ETH", "USB_F_", "USB_CONFIGFS", "USB_LIBCOMPOSITE", "USB_G_", "USB_MUSB", "USB_SUNXI", "USB_U_ETHER"],
        ),
        None => {
            let _ = writeln!(out, "-- /proc/config.gz: not available");
        }
    }

    section(out, "gadget kernel modules on disk");
    let mut hits = Vec::new();
    let pred = |n: &str| n.ends_with(".ko") && GADGET_MODULES.iter().any(|m| n.starts_with(m));
    for root in ["/lib/modules", "/usr/lib/modules", "/ebrmain", "/mnt/secure", "/system"] {
        find(Path::new(root), 7, &pred, &mut hits);
    }
    let _ = writeln!(out, "{} found", hits.len());
    for h in &hits {
        let _ = writeln!(out, "   {h}");
    }
    ls(out, "/lib/modules", None);

    section(out, "usb-related firmware files");
    let mut hits = Vec::new();
    let pred = |n: &str| {
        let l = n.to_ascii_lowercase();
        l.contains("usb") || l.contains("gadget") || l.contains("storage")
    };
    for root in ["/ebrmain/bin", "/ebrmain/scripts", "/ebrmain/config", "/etc", "/usr/sbin", "/sbin", "/usr/bin"] {
        find(Path::new(root), 3, &pred, &mut hits);
    }
    for h in &hits {
        let _ = writeln!(out, "   {h}");
    }

    section(out, "usb gadget details (round 2)");
    for dir in [
        "/sys/class/android_usb/android0",
        "/sys/class/android_usb/f_acm",
        "/sys/class/android_usb/f_rndis",
        "/sys/class/android_usb/f_ffs",
    ] {
        ls(out, dir, None);
    }
    for attr in ["idVendor", "idProduct", "iManufacturer", "iProduct", "iSerial", "state", "bDeviceClass"] {
        let p = format!("/sys/class/android_usb/android0/{attr}");
        if let Ok(v) = fs::read_to_string(&p) {
            let _ = writeln!(out, "{p}: {}", v.trim());
        }
    }
    for p in [
        "/bin/su",
        "/bin/busybox",
        "/sys/class/android_usb/android0/enable",
        "/sys/class/android_usb/android0/functions",
        "/sys/class/android_usb/android0/idProduct",
        "/sys/class/android_usb/f_acm/instances",
        "/sys/class/android_usb/f_rndis/ethaddr",
        "/dev",
        "/mnt/secure",
    ] {
        stat(out, p);
    }
    ls(out, "/dev", Some(&["ttygs", "android", "usb", "mtp", "ffs", "acm", "gadget"]));
    for p in ["/lib/modules/ins_usbnet.sh", "/lib/modules/rm_usbnet.sh", "/lib/modules/ins_usb_mod.sh", "/lib/modules/rm_usb_mod.sh", "/lib/modules/usb_test.sh"] {
        cat(out, p);
    }
    if let Ok(s) = fs::read_to_string("/etc/hotplug/usb.agent") {
        let _ = writeln!(out, "-- /etc/hotplug/usb.agent (first 3 KiB):\n{}", &s[..s.len().min(3072)]);
    }

    section(out, "network");
    ls(out, "/sys/class/net", None);
    if let Ok(rd) = fs::read_dir("/sys/class/net") {
        for e in rd.flatten() {
            let p = e.path();
            let addr = fs::read_to_string(p.join("address")).unwrap_or_default();
            let state = fs::read_to_string(p.join("operstate")).unwrap_or_default();
            let _ = writeln!(out, "{}: {} {}", e.file_name().to_string_lossy(), addr.trim(), state.trim());
        }
    }
    let _ = writeln!(out, "ipv4: {:?}", crate::net::interfaces());

    section(out, "who writes android_usb (slow)");
    let mut hits = Vec::new();
    for root in ["/ebrmain", "/etc", "/lib/modules", "/usr/sbin", "/sbin", "/usr/bin", "/bin", "/usr/local"] {
        grep_files(Path::new(root), 4, b"android_usb", &mut hits);
    }
    for h in &hits {
        let _ = writeln!(out, "   {h}");
    }

    section(out, "done");
}
