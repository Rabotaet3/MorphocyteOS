//! Runtime files belong to a single session. Never traverse links or delete
//! arbitrary directory contents, even when running as administrator.
use std::{
    fs::{self, File, OpenOptions},
    io, net::{SocketAddr, TcpListener},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    time::{Duration, SystemTime},
};
use serde_json::Value;

const LEASE: &str = ".atlas-session";
const REPARSE: u32 = 0x400;

fn plain_directory(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| m.is_dir() && m.file_attributes() & REPARSE == 0)
}

fn lock(dir: &Path, new: bool) -> io::Result<File> {
    OpenOptions::new().write(true).share_mode(0).create_new(new).open(dir.join(LEASE))
}

pub(super) fn create(dir: &Path) -> io::Result<File> {
    let parent = dir.parent().expect("runtime parent");
    fs::create_dir_all(parent)?;
    if !plain_directory(parent) {
        return Err(io::Error::other("Недопустимый путь к временным файлам VPN."));
    }
    fs::create_dir(dir)?;
    lock(dir, true).inspect_err(|_| { let _ = fs::remove_dir(dir); })
}

fn managed(name: &str) -> bool {
    matches!(name, "sing-box.json" | "geoip.dat" | "geosite.dat" | LEASE)
        || name.strip_prefix("xray-").and_then(|s| s.strip_suffix(".json"))
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
}

pub(super) fn remove(dir: &Path, lease: Option<File>) {
    if !plain_directory(dir) { return; }
    let Ok(files) = fs::read_dir(dir) else { return };
    let mut clean = true;
    for file in files {
        let Ok(file) = file else { clean = false; continue };
        let name = file.file_name();
        if name == LEASE { continue; }
        if !name.to_str().is_some_and(managed)
            || !file.metadata().is_ok_and(|m| m.is_file() && m.file_attributes() & REPARSE == 0)
            || fs::remove_file(file.path()).is_err() { clean = false; }
    }
    // Leave the marker if e.g. an antivirus still has a file open. A later
    // startup can retry even if sing-box.json has already gone.
    if !clean { return; }
    if let Some(file) = lease {
        drop(file);
        if fs::remove_file(dir.join(LEASE)).is_err() { return; }
    }
    let _ = fs::remove_dir(dir);
}

// Unmarked sessions from older versions: require a matching controller secret,
// a grace period, and a free loopback port. Fail closed on any ambiguity.
fn legacy_idle(dir: &Path, id: &str, now: SystemTime) -> Option<TcpListener> {
    let path = dir.join("sing-box.json");
    let meta = path.symlink_metadata().ok()?;
    if meta.len() > 8 * 1024 * 1024 || now.duration_since(meta.modified().ok()?).ok()? < Duration::from_secs(900) {
        return None;
    }
    let config: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    let api = &config["experimental"]["clash_api"];
    let secret = api["secret"].as_str()?;
    let addr: SocketAddr = api["external_controller"].as_str()?.parse().ok()?;
    if secret.len() != 64 || !secret.starts_with(id) || !secret.bytes().all(|b| b.is_ascii_hexdigit())
        || addr.ip() != std::net::Ipv4Addr::LOCALHOST || addr.port() == 0 { return None; }
    TcpListener::bind(addr).ok()
}

pub(super) fn sweep(root: &Path, now: SystemTime) {
    let parent = root.join(".runtime-native");
    if !plain_directory(&parent) { return; }
    let Ok(entries) = fs::read_dir(&parent) else { return };
    for entry in entries.flatten() {
        let dir = entry.path();
        let Some(id) = dir.file_name().and_then(|v| v.to_str()) else { continue };
        if id.len() != 24 || !id.bytes().all(|b| b.is_ascii_hexdigit()) || !plain_directory(&dir) { continue; }
        let Ok(mut files) = fs::read_dir(&dir) else { continue };
        if !files.all(|v| v.is_ok_and(|f| f.file_name().to_str().is_some_and(managed)
            && f.metadata().is_ok_and(|m| m.is_file() && m.file_attributes() & REPARSE == 0))) { continue; }
        if dir.join(LEASE).try_exists().unwrap_or(true) {
            if let Ok(lease) = lock(&dir, false) { remove(&dir, Some(lease)); }
        } else if let Some(_port) = legacy_idle(&dir, id, now) {
            remove(&dir, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sweep_preserves_live_and_unrelated_paths_and_recovers_after_crash() {
        let root = std::env::temp_dir().join(super::super::random_token().unwrap());
        let dir = root.join(".runtime-native").join("a".repeat(24));
        let lease = create(&dir).unwrap();
        fs::write(dir.join("xray-0.json"), b"{}").unwrap();
        let future = SystemTime::now() + Duration::from_secs(3600);
        sweep(&root, future);
        assert!(dir.join("xray-0.json").exists());
        drop(lease);
        fs::write(dir.join("unrelated.txt"), b"user").unwrap();
        sweep(&root, future);
        assert!(dir.join("xray-0.json").exists());
        fs::remove_file(dir.join("unrelated.txt")).unwrap();
        sweep(&root, future);
        assert!(!dir.exists());
        fs::create_dir(&dir).unwrap();
        let port = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let write = |token: &str| fs::write(dir.join("sing-box.json"),serde_json::json!({
            "experimental":{"clash_api":{"secret":token,"external_controller":port.local_addr().unwrap().to_string()}}
        }).to_string()).unwrap();
        write(&"b".repeat(64));
        sweep(&root, future);
        assert!(dir.exists());
        write(&"a".repeat(64));
        sweep(&root, future);
        assert!(dir.exists());
        drop(port);
        sweep(&root, SystemTime::now());
        assert!(dir.exists());
        sweep(&root, future);
        assert!(!dir.exists());
        fs::remove_dir(root.join(".runtime-native")).unwrap();
        fs::remove_dir(root).unwrap();
    }
}
