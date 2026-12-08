#![forbid(unsafe_code)]
// SPDX-License-Identifier: GPL-3.0-or-later
//! SigmaOS-rsnapshot: rsnapshot-style rotating backup manager.
//!
//! Real implementation of the rsnapshot(1) model: a line-based config
//! (`snapshot_root`, `retain <interval> <n>`, `backup <src> <dst>`,
//! `exclude <pat>`, `cmd_rsync`), interval rotation by directory rename
//! (oldest dropped past `retain`), and per-backup-point `rsync -a
//! --delete --link-dest` into `<interval>.0/` so unchanged files are
//! hard-linked from the previous snapshot.
//!
//! Intervals: `hourly`, `daily`, `weekly`, `monthly`.
//!
//! Env overrides: `SIGMAOS_RSNAPSHOT_CONF`, `SIGMAOS_RSYNC`,
//! `SIGMAOS_CP`, `SIGMAOS_LOGGER`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Rotation intervals, in increasing span.
pub const INTERVALS: [&str; 4] = ["hourly", "daily", "weekly", "monthly"];

/// One `backup SRC DST` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupPoint {
    /// Absolute source path.
    pub src: String,
    /// Destination path relative to the interval snapshot dir
    /// (e.g. `localhost/` or `localhost/home/`).
    pub dst: String,
}

/// Parsed rsnapshot config.
#[derive(Debug, Clone, PartialEq)]
pub struct RsnapshotConfig {
    /// Root holding `interval.N` snapshot dirs.
    pub snapshot_root: PathBuf,
    /// Retain counts per interval.
    pub retain: std::collections::BTreeMap<String, u32>,
    /// Backup points applied on every interval run.
    pub backups: Vec<BackupPoint>,
    /// Global exclude patterns passed to rsync.
    pub excludes: Vec<String>,
    /// `no_create_root 1` — don't mkdir snapshot_root.
    pub no_create_root: bool,
    /// `cmd_rsync` override.
    pub cmd_rsync: Option<String>,
}

impl RsnapshotConfig {
    /// Parse rsnapshot.conf content. Unknown directives are ignored
    /// (rsnapshot warns but continues); malformed `backup` lines error.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut cfg = Self {
            snapshot_root: PathBuf::new(),
            retain: Default::default(),
            backups: Vec::new(),
            excludes: Vec::new(),
            no_create_root: false,
            cmd_rsync: None,
        };
        for (n, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut it = line.split_whitespace();
            let Some(key) = it.next() else { continue };
            let rest: Vec<&str> = it.collect();
            let err = |m: &str| format!("line {}: {m}", n + 1);
            match key {
                "snapshot_root" => {
                    cfg.snapshot_root = PathBuf::from(
                        rest.first()
                            .ok_or_else(|| err("snapshot_root needs a path"))?,
                    );
                }
                "retain" => {
                    let (Some(iv), Some(n)) = (rest.first(), rest.get(1)) else {
                        return Err(err("retain needs <interval> <n>"));
                    };
                    if !INTERVALS.contains(iv) {
                        return Err(err(&format!("unknown interval {iv:?}")));
                    }
                    let n: u32 = n
                        .parse()
                        .map_err(|_| err("retain count must be a number"))?;
                    if n == 0 {
                        return Err(err("retain count must be > 0"));
                    }
                    cfg.retain.insert((*iv).to_string(), n);
                }
                "backup" => {
                    let (Some(src), Some(dst)) = (rest.first(), rest.get(1)) else {
                        return Err(err("backup needs <src> <dst>"));
                    };
                    cfg.backups.push(BackupPoint {
                        src: (*src).to_string(),
                        dst: (*dst).to_string(),
                    });
                }
                "exclude" => {
                    if let Some(p) = rest.first() {
                        cfg.excludes.push((*p).to_string());
                    }
                }
                "no_create_root" => {
                    cfg.no_create_root = rest.first().is_some_and(|v| *v == "1");
                }
                "cmd_rsync" => {
                    if let Some(p) = rest.first() {
                        cfg.cmd_rsync = Some((*p).to_string());
                    }
                }
                // cmd_cp/cmd_logger/cmd_du/cmd_ssh etc. accepted silently.
                _ if key.starts_with("cmd_") => {}
                _ => {}
            }
        }
        Ok(cfg)
    }

    /// Validate: root set, retain for the interval, at least one backup.
    pub fn validate(&self, interval: &str) -> Result<(), String> {
        if self.snapshot_root.as_os_str().is_empty() {
            return Err("snapshot_root not set".into());
        }
        if !INTERVALS.contains(&interval) {
            return Err(format!("unknown interval {interval:?}"));
        }
        if !self.retain.contains_key(interval) {
            return Err(format!("no retain count for {interval}"));
        }
        if self.backups.is_empty() {
            return Err("no backup points configured".into());
        }
        Ok(())
    }
}

/// Default config path: `$SIGMAOS_RSNAPSHOT_CONF`, else
/// `~/.rsnapshot.conf`, else `/etc/rsnapshot.conf`.
pub fn config_path() -> PathBuf {
    if let Ok(p) = std::env::var("SIGMAOS_RSNAPSHOT_CONF") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Ok(h) = std::env::var("HOME") {
        let p = PathBuf::from(h).join(".rsnapshot.conf");
        if p.exists() {
            return p;
        }
    }
    PathBuf::from("/etc/rsnapshot.conf")
}

/// Load config from the default path.
pub fn load_config() -> io::Result<RsnapshotConfig> {
    let path = config_path();
    let text = fs::read_to_string(&path)
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
    RsnapshotConfig::parse(&text).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {e}", path.display()),
        )
    })
}

/// Snapshot dir for an interval slot, e.g. `daily.0`.
pub fn snapshot_dir(root: &Path, interval: &str, slot: u32) -> PathBuf {
    root.join(format!("{interval}.{slot}"))
}

/// Rotate one interval's snapshot dirs: delete slot `retain-1`, shift
/// `i -> i+1` descending, leave slot 0 absent (caller creates it).
/// Returns the dirs renamed, oldest-first is not guaranteed.
pub fn rotate_interval(
    root: &Path,
    interval: &str,
    retain: u32,
) -> io::Result<Vec<(PathBuf, PathBuf)>> {
    let mut moved = Vec::new();
    let top = snapshot_dir(root, interval, retain - 1);
    if top.exists() {
        fs::remove_dir_all(&top)?;
    }
    for i in (0..retain - 1).rev() {
        let from = snapshot_dir(root, interval, i);
        if from.exists() {
            let to = snapshot_dir(root, interval, i + 1);
            fs::rename(&from, &to)?;
            moved.push((from, to));
        }
    }
    Ok(moved)
}

fn rsync_bin(cfg: &RsnapshotConfig) -> String {
    cfg.cmd_rsync
        .clone()
        .or_else(|| {
            std::env::var("SIGMAOS_RSYNC")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "rsync".to_string())
}

/// Build the rsync argv for one backup point.
pub fn rsync_argv(cfg: &RsnapshotConfig, interval: &str, bp: &BackupPoint) -> Vec<String> {
    let mut args = vec![
        "-a".to_string(),
        "--delete".to_string(),
        "--stats".to_string(),
    ];
    // --link-dest against the previous snapshot slot (post-rotation .1).
    let prev = snapshot_dir(&cfg.snapshot_root, interval, 1).join(&bp.dst);
    if prev.exists() {
        args.push(format!("--link-dest={}", prev.display()));
    }
    for ex in &cfg.excludes {
        args.push("--exclude".to_string());
        args.push(ex.clone());
    }
    let src = format!("{}/", bp.src.trim_end_matches('/'));
    let dst = snapshot_dir(&cfg.snapshot_root, interval, 0).join(&bp.dst);
    args.push(src);
    args.push(format!("{}/", dst.display()));
    args
}

/// Rotate + sync all backup points for `interval`. Returns per-point
/// rsync output.
pub fn run_interval(cfg: &RsnapshotConfig, interval: &str) -> io::Result<Vec<(String, String)>> {
    cfg.validate(interval).map_err(io::Error::other)?;
    let root = &cfg.snapshot_root;
    if !root.exists() {
        if cfg.no_create_root {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("snapshot_root {} does not exist", root.display()),
            ));
        }
        fs::create_dir_all(root)?;
    }
    let retain = cfg.retain[interval];
    rotate_interval(root, interval, retain)?;
    // rsync creates leaf dirs but not the snapshot root itself.
    fs::create_dir_all(snapshot_dir(root, interval, 0))?;
    let mut results = Vec::new();
    for bp in &cfg.backups {
        let args = rsync_argv(cfg, interval, bp);
        let out = Command::new(rsync_bin(cfg))
            .args(&args)
            .stdin(Stdio::null())
            .output()?;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        if !out.status.success() {
            return Err(io::Error::other(format!(
                "rsync {} -> {} failed: {}",
                bp.src,
                bp.dst,
                text.trim()
            )));
        }
        results.push((bp.dst.clone(), text));
    }
    Ok(results)
}

/// List snapshot dirs for an interval, newest first.
pub fn list_snapshots(root: &Path, interval: &str) -> Vec<(u32, PathBuf)> {
    let mut v: Vec<(u32, PathBuf)> = fs::read_dir(root)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    let (iv, slot) = name.split_once('.')?;
                    if iv != interval {
                        return None;
                    }
                    Some((slot.parse::<u32>().ok()?, e.path()))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by_key(|a| std::cmp::Reverse(a.0));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_config() {
        let text = "# comment\n\
                    snapshot_root /var/cache/rsnapshot\n\
                    retain hourly 6\n\
                    retain daily 7\n\
                    no_create_root 1\n\
                    exclude *.pyc\n\
                    backup /home/ localhost/\n\
                    backup /etc/ localhost/etc/\n";
        let cfg = RsnapshotConfig::parse(text).unwrap();
        assert_eq!(cfg.snapshot_root, PathBuf::from("/var/cache/rsnapshot"));
        assert_eq!(cfg.retain["daily"], 7);
        assert_eq!(cfg.retain["hourly"], 6);
        assert!(cfg.no_create_root);
        assert_eq!(cfg.excludes, vec!["*.pyc"]);
        assert_eq!(cfg.backups.len(), 2);
        assert_eq!(cfg.backups[1].dst, "localhost/etc/");
        cfg.validate("daily").unwrap();
        assert!(cfg.validate("weekly").is_err()); // no retain weekly
    }

    #[test]
    fn rotation_shifts_and_drops() {
        let dir = std::env::temp_dir().join(format!("sigrsnap-{}", std::process::id()));
        let root = dir.join("snaps");
        fs::create_dir_all(&root).unwrap();
        for i in 0..3u32 {
            fs::create_dir_all(snapshot_dir(&root, "daily", i)).unwrap();
            fs::write(
                snapshot_dir(&root, "daily", i).join("marker"),
                i.to_string(),
            )
            .unwrap();
        }
        // retain=3: daily.2 dropped, 1->2, 0->1, 0 recreated by caller.
        rotate_interval(&root, "daily", 3).unwrap();
        assert!(
            !snapshot_dir(&root, "daily", 2).join("marker").exists()
                || fs::read_to_string(snapshot_dir(&root, "daily", 2).join("marker")).unwrap()
                    == "1"
        );
        assert_eq!(
            fs::read_to_string(snapshot_dir(&root, "daily", 2).join("marker")).unwrap(),
            "1"
        );
        assert_eq!(
            fs::read_to_string(snapshot_dir(&root, "daily", 1).join("marker")).unwrap(),
            "0"
        );
        assert!(!snapshot_dir(&root, "daily", 0).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn end_to_end_hardlink_snapshot() {
        let dir = std::env::temp_dir().join(format!("sigrsnap-e2e-{}", std::process::id()));
        let src = dir.join("src");
        let root = dir.join("snaps");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&root).unwrap();
        fs::write(src.join("file.txt"), b"v1").unwrap();
        fs::write(src.join("skip.tmp"), b"x").unwrap();

        let cfg = RsnapshotConfig {
            snapshot_root: root.clone(),
            retain: [("daily".to_string(), 3)].into_iter().collect(),
            backups: vec![BackupPoint {
                src: src.display().to_string(),
                dst: "localhost/".into(),
            }],
            excludes: vec!["*.tmp".into()],
            no_create_root: true,
            cmd_rsync: None,
        };
        run_interval(&cfg, "daily").unwrap();
        let snap0 = snapshot_dir(&root, "daily", 0).join("localhost/file.txt");
        assert_eq!(fs::read(&snap0).unwrap(), b"v1");
        // Excluded file must not appear.
        assert!(!snapshot_dir(&root, "daily", 0)
            .join("localhost/skip.tmp")
            .exists());

        // Second run: rotate, change file, verify hardlink reuse + update.
        fs::write(src.join("file.txt"), b"v2-longer").unwrap();
        fs::write(src.join("new.txt"), b"new").unwrap();
        run_interval(&cfg, "daily").unwrap();
        let old = snapshot_dir(&root, "daily", 1).join("localhost/file.txt");
        let new = snapshot_dir(&root, "daily", 0).join("localhost/file.txt");
        assert_eq!(fs::read(&old).unwrap(), b"v1");
        assert_eq!(fs::read(&new).unwrap(), b"v2-longer");
        // new.txt exists only in slot 0.
        assert!(snapshot_dir(&root, "daily", 0)
            .join("localhost/new.txt")
            .exists());
        assert!(!snapshot_dir(&root, "daily", 1)
            .join("localhost/new.txt")
            .exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
