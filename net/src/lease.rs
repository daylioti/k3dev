//! Pod address leases: one file per address under a directory of the server
//! container's own filesystem, holding `container-id namespace/pod`. The
//! watcher reads the same files to name pods.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::net::Ipv4Addr;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use crate::addr::PodRange;

const DIR: &str = "/run/k3dev-net";

pub struct Leases {
    dir: PathBuf,
}

impl Leases {
    pub fn open() -> Self {
        Self { dir: DIR.into() }
    }

    fn leases(&self) -> PathBuf {
        self.dir.join("leases")
    }

    /// Forget every lease. Pods never outlive the server container's network
    /// namespace, so a fresh start has none.
    pub fn reset(&self) -> io::Result<()> {
        match fs::remove_dir_all(&self.dir) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        fs::create_dir_all(self.leases())
    }

    /// Exclusive until the returned file closes: the runtime wires several
    /// pods at once.
    fn lock(&self) -> io::Result<fs::File> {
        fs::create_dir_all(self.leases())?;
        let file = fs::File::create(self.dir.join("lock"))?;
        // SAFETY: flock on a descriptor this function owns
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(file)
    }

    /// Lease an address to a container, or return the one it holds. Addresses
    /// are handed out in turn, so a deleted pod's isn't reused right away:
    /// connections still in the kernel's table keep pointing at the old pod.
    pub fn take(&self, range: PodRange, container: &str, pod: &str) -> io::Result<Ipv4Addr> {
        let _lock = self.lock()?;
        if let Some(ip) = self.find(container)? {
            return Ok(ip);
        }
        let last_path = self.dir.join("last");
        let last: Option<Ipv4Addr> = fs::read_to_string(&last_path)
            .ok()
            .and_then(|s| s.trim().parse().ok());
        let after = range.hosts().filter(|ip| last.is_none_or(|l| *ip > l));
        let before = range.hosts().filter(|ip| last.is_some_and(|l| *ip <= l));
        let free = after
            .chain(before)
            .find(|ip| !self.leases().join(ip.to_string()).exists())
            .ok_or_else(|| io::Error::other(format!("no free address in {}", range)))?;
        fs::write(
            self.leases().join(free.to_string()),
            format!("{} {}\n", container, pod),
        )?;
        fs::write(last_path, free.to_string())?;
        Ok(free)
    }

    /// The address a container holds
    pub fn find(&self, container: &str) -> io::Result<Option<Ipv4Addr>> {
        Ok(self
            .read()?
            .into_iter()
            .find(|(_, (id, _))| id == container)
            .map(|(ip, _)| ip))
    }

    /// Release what the container holds; nothing to release is fine.
    pub fn release(&self, container: &str) -> io::Result<()> {
        let _lock = self.lock()?;
        if let Some(ip) = self.find(container)? {
            fs::remove_file(self.leases().join(ip.to_string()))?;
        }
        Ok(())
    }

    /// Address → (container id, "namespace/pod")
    pub fn read(&self) -> io::Result<HashMap<Ipv4Addr, (String, String)>> {
        let mut out = HashMap::new();
        let entries = match fs::read_dir(self.leases()) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
            entries => entries?,
        };
        for path in entries.flatten().map(|e| e.path()) {
            if let Some((ip, lease)) = read_lease(&path) {
                out.insert(ip, lease);
            }
        }
        Ok(out)
    }
}

fn read_lease(path: &Path) -> Option<(Ipv4Addr, (String, String))> {
    let ip = path.file_name()?.to_str()?.parse().ok()?;
    let text = fs::read_to_string(path).ok()?;
    let (id, pod) = text.trim().split_once(' ')?;
    Some((ip, (id.to_string(), pod.to_string())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leases(name: &str) -> Leases {
        let dir = std::env::temp_dir().join(format!("k3dev-net-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        Leases { dir }
    }

    #[test]
    fn hands_out_addresses_in_turn_and_wraps() {
        let l = leases("turn");
        let range: PodRange = "10.42.0.0/24".parse().unwrap();
        let ip = |last| Ipv4Addr::new(10, 42, 0, last);
        assert_eq!(l.take(range, "a", "ns/a").unwrap(), ip(2));
        assert_eq!(l.take(range, "b", "ns/b").unwrap(), ip(3));
        // Asked again: the same address
        assert_eq!(l.take(range, "a", "ns/a").unwrap(), ip(2));
        l.release("a").unwrap();
        l.release("a").unwrap();
        // Not the one just released
        assert_eq!(l.take(range, "c", "ns/c").unwrap(), ip(4));
        assert_eq!(l.read().unwrap()[&ip(4)].1, "ns/c");

        for i in 5..=254 {
            l.take(range, &format!("x{}", i), "ns/x").unwrap();
        }
        assert_eq!(l.take(range, "d", "ns/d").unwrap(), ip(2));
        let full = l.take(range, "e", "ns/e").unwrap_err();
        assert!(full.to_string().contains("no free address"));

        l.reset().unwrap();
        assert!(l.read().unwrap().is_empty());
        let _ = fs::remove_dir_all(&l.dir);
    }
}
