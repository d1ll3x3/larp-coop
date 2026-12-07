//! `larp-coop-tune.txt`: `name=value` lines that change how stand-ins are
//! moved while the game runs (see [`crate::walk::Tune`] for the names),
//! read again whenever the file's modification time changes (looked at
//! once a second). Beside the DLL, or `LARP_COOP_TUNE`.

use std::path::PathBuf;
use std::time::SystemTime;

use crate::walk::Tune;

pub const FILE_NAME: &str = "larp-coop-tune.txt";
pub const LOOK_EVERY_MS: f64 = 1000.0;

#[derive(Debug)]
pub struct TuneFile {
    path: PathBuf,
    stamp: Option<SystemTime>,
    looked_ms: f64,
    current: Tune,
}

impl TuneFile {
    pub fn new(path: PathBuf) -> TuneFile {
        TuneFile { path, stamp: None, looked_ms: f64::MIN, current: Tune::DEFAULT }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    pub fn current(&self) -> Tune {
        self.current
    }

    /// The new tuning if the file changed since the last look (at most once
    /// per [`LOOK_EVERY_MS`]); a removed file brings back the defaults.
    pub fn poll(&mut self, now_ms: f64) -> Option<Tune> {
        if now_ms - self.looked_ms < LOOK_EVERY_MS {
            return None;
        }
        self.looked_ms = now_ms;
        let stamp = std::fs::metadata(&self.path).and_then(|m| m.modified()).ok();
        if stamp == self.stamp {
            return None;
        }
        self.stamp = stamp;
        let text = std::fs::read_to_string(&self.path).unwrap_or_default();
        let tune = Tune::DEFAULT.with(&text);
        if tune == self.current {
            return None;
        }
        self.current = tune;
        Some(tune)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn the_file_is_read_again_when_it_changes() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("tune-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut f = TuneFile::new(path.clone());
        assert_eq!(f.poll(0.0), None, "no file: defaults, nothing new");
        std::fs::write(&path, "warp_m=22\nretell_m=1.2\n").unwrap();
        assert_eq!(f.poll(500.0), None, "not looked at again within a second");
        let t = f.poll(1000.0).expect("changed");
        assert_eq!((t.warp_m, t.retell_m), (22.0, 1.2));
        assert_eq!(f.poll(2000.0), None, "unchanged");
        // Changed again (a later modification time).
        std::fs::write(&path, "warp_m=30\n").unwrap();
        let later = SystemTime::now() + Duration::from_secs(5);
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(later).unwrap();
        let t = f.poll(3000.0).expect("changed again");
        assert_eq!((t.warp_m, t.retell_m), (30.0, Tune::DEFAULT.retell_m));
        std::fs::remove_file(&path).unwrap();
        assert_eq!(f.poll(4000.0), Some(Tune::DEFAULT), "removed: defaults again");
        assert_eq!(f.current(), Tune::DEFAULT);
    }
}
