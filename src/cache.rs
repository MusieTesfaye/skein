//! Keeps programs that were built, so that nothing is compiled twice. A program is found by a hash of all that it is
//! made of: the C code, the flags, and the C compiler. It is never out of date, so nothing has to be cleaned by hand.

use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub struct Cache {
    dir: PathBuf,
}

impl Cache {
    /// None if there is no safe place for it: a directory that only this user can change.
    pub fn open() -> Option<Cache> {
        let set = |n: &str| std::env::var_os(n).filter(|v| !v.is_empty()).map(PathBuf::from);
        let dir = match set("SKEIN_CACHE") {
            Some(d) if d.as_os_str() == "off" => return None,
            Some(d) => d,
            None => set("XDG_CACHE_HOME").or_else(|| Some(set("HOME")?.join(".cache")))?.join("skein"),
        };
        if !dir.is_absolute() {
            return None;
        }
        let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir);
        let (m, me) = (std::fs::symlink_metadata(&dir).ok()?, std::fs::metadata("/proc/self").ok()?);
        (m.is_dir() && m.uid() == me.uid() && m.mode() & 0o022 == 0).then_some(Cache { dir })
    }
    /// The file of a program, if it was built before.
    pub fn get(&self, key: &str) -> Option<PathBuf> {
        let f = self.dir.join(key);
        // What was used last is kept the longest.
        let _ = std::fs::File::open(&f).ok()?.set_modified(SystemTime::now());
        Some(f)
    }
    /// Where to build a program, before `put` gives it its name in one step.
    pub fn new_file(&self) -> PathBuf {
        self.dir.join(format!("new-{}", std::process::id()))
    }
    pub fn put(&self, key: &str, from: &Path) -> std::io::Result<PathBuf> {
        let f = self.dir.join(key);
        std::fs::rename(from, &f)?;
        self.prune(256 << 20);
        Ok(f)
    }
    fn prune(&self, limit: u64) {
        let Ok(dir) = std::fs::read_dir(&self.dir) else { return };
        let mut all = Vec::new();
        for f in dir.flatten() {
            let (name, Ok(m)) = (f.file_name(), f.metadata()) else { continue };
            let (name, at) = (name.to_string_lossy(), m.modified().unwrap_or(SystemTime::UNIX_EPOCH));
            if name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
                all.push((at, m.len(), f.path()));
            } else if name.starts_with("new-") && at.elapsed().is_ok_and(|t| t > Duration::from_secs(86400)) {
                let _ = std::fs::remove_file(f.path()); // left by one that was stopped
            }
        }
        let mut size: u64 = all.iter().map(|f| f.1).sum();
        if size > limit {
            all.sort();
            for (_, n, f) in all {
                if size <= limit / 8 * 7 {
                    break;
                }
                if std::fs::remove_file(f).is_ok() {
                    size -= n;
                }
            }
        }
    }
}

/// The name for a program that is made of these parts. None if it is not clear which C compiler this is.
pub fn key(cc: &std::ffi::OsStr, parts: &[&str]) -> Option<String> {
    let cc = Path::new(cc);
    let found = if cc.components().count() > 1 {
        cc.to_path_buf()
    } else {
        std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(cc)).find(|f| f.is_file())?
    };
    let found = std::fs::canonicalize(found).ok()?;
    let m = std::fs::metadata(&found).ok()?;
    let mut text = String::new();
    // With its length in front, no part can run over into the next.
    let mut add = |s: &str| text += &format!("{}:{s}\n", s.len());
    add(env!("CARGO_PKG_VERSION"));
    add(&format!("{} {} {}.{}", found.display(), m.len(), m.mtime(), m.mtime_nsec()));
    for name in ["CPATH", "C_INCLUDE_PATH", "LIBRARY_PATH", "COMPILER_PATH", "GCC_EXEC_PREFIX"] {
        add(&format!("{:?}", std::env::var_os(name)));
    }
    parts.iter().for_each(|p| add(p));
    Some(sha256(text.as_bytes()))
}

fn sha256(data: &[u8]) -> String {
    // The constants are the first bits of the roots of the first primes.
    let primes = (2u64..).filter(|n| (2..*n).take_while(|d| d * d <= *n).all(|d| n % d != 0));
    let bits = |x: f64| ((x - x.floor()) * 4294967296.0) as u32;
    let k: Vec<u32> = primes.clone().take(64).map(|p| bits((p as f64).cbrt())).collect();
    let mut h: Vec<u32> = primes.take(8).map(|p| bits((p as f64).sqrt())).collect();
    let mut all = data.to_vec();
    all.push(0x80);
    all.resize(all.len().next_multiple_of(64) + if all.len() % 64 > 56 || all.len() % 64 == 0 { 64 } else { 0 }, 0);
    let end = all.len() - 8;
    all[end..].copy_from_slice(&(data.len() as u64 * 8).to_be_bytes());
    let mut w = [0u32; 64];
    for block in all.chunks(64) {
        for (w, b) in w.iter_mut().zip(block.chunks(4)) {
            *w = u32::from_be_bytes(b.try_into().unwrap());
        }
        for i in 16..64 {
            let (a, b) = (w[i - 15], w[i - 2]);
            let (a, b) = (a.rotate_right(7) ^ a.rotate_right(18) ^ a >> 3, b.rotate_right(17) ^ b.rotate_right(19) ^ b >> 10);
            w[i] = w[i - 16].wrapping_add(a).wrapping_add(w[i - 7]).wrapping_add(b);
        }
        let mut v: [u32; 8] = h[..].try_into().unwrap();
        for i in 0..64 {
            let [a, b, c, d, e, f, g, x] = v;
            let s = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let t = x.wrapping_add(s).wrapping_add(e & f ^ !e & g).wrapping_add(k[i]).wrapping_add(w[i]);
            let s = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            v = [t.wrapping_add(s).wrapping_add(a & b ^ a & c ^ b & c), a, b, c, d.wrapping_add(t), e, f, g];
        }
        h.iter_mut().zip(v).for_each(|(h, v)| *h = h.wrapping_add(v));
    }
    h.iter().map(|h| format!("{h:08x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::sha256;
    /// Compared with `sha256sum`, for all lengths around the ends of a block.
    #[test]
    fn sha256_is_right() {
        use std::io::Write;
        assert_eq!(sha256(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        for n in [0, 1, 54, 55, 56, 57, 63, 64, 65, 118, 119, 120, 121, 128, 5000] {
            let data: Vec<u8> = (0..n).map(|i| (i * 7 + n) as u8).collect();
            let mut c = std::process::Command::new("sha256sum").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
            c.stdin.take().unwrap().write_all(&data).unwrap();
            let o = c.wait_with_output().unwrap();
            assert_eq!(sha256(&data), String::from_utf8_lossy(&o.stdout[..64]), "{n} bytes");
        }
    }
}
