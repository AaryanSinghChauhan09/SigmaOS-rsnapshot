#![forbid(unsafe_code)]
//! SigmaOS-rsnapshot — rotating snapshot backup CLI.
//!
//! Commands:
//!   check [interval]        — validate config (like `rsnapshot configtest`)
//!   run <interval>          — rotate + sync (hourly|daily|weekly|monthly)
//!   list [interval]         — show snapshot dirs
//!   restore <snap> <rel> <dst> — copy a path out of a snapshot
//!   config                  — show config path

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use rsnapshot::{config_path, list_snapshots, load_config, run_interval, snapshot_dir, INTERVALS};

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("sigmaos-rsnapshot: {msg}");
    ExitCode::FAILURE
}

const USAGE: &str = "usage: sigmaos-rsnapshot <command>\n\
         \n\
         commands:\n\
         \x20 check [interval]\n\
         \x20 run <interval>        (hourly|daily|weekly|monthly)\n\
         \x20 list [interval]\n\
         \x20 restore <interval.N> <rel-path> <dest>\n\
         \x20 config";

fn usage() -> ! {
    eprintln!("{USAGE}");
    std::process::exit(2);
}

fn help() -> ! {
    println!("{USAGE}");
    std::process::exit(0);
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        help();
    }
    let Some((cmd, rest)) = args.split_first() else {
        usage();
    };
    match cmd.as_str() {
        "config" => {
            println!("{}", config_path().display());
            ExitCode::SUCCESS
        }
        "check" => {
            let cfg = match load_config() {
                Ok(c) => c,
                Err(e) => return fail(e),
            };
            let intervals: Vec<&str> = if let Some(iv) = rest.first() {
                vec![iv.as_str()]
            } else {
                INTERVALS.to_vec()
            };
            let mut ok = true;
            for iv in intervals {
                match cfg.validate(iv) {
                    Ok(()) => println!("{iv}: ok (retain={})", cfg.retain[iv]),
                    Err(e) => {
                        println!("{iv}: {e}");
                        ok = false;
                    }
                }
            }
            println!(
                "snapshot_root: {} ({} backup points)",
                cfg.snapshot_root.display(),
                cfg.backups.len()
            );
            if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        "run" => {
            let Some(iv) = rest.first() else {
                return fail("usage: run <hourly|daily|weekly|monthly>");
            };
            let cfg = match load_config() {
                Ok(c) => c,
                Err(e) => return fail(e),
            };
            match run_interval(&cfg, iv) {
                Ok(results) => {
                    for (dst, out) in &results {
                        // Print the rsync stats tail only.
                        let tail: Vec<&str> = out.lines().rev().take(4).collect();
                        println!("{iv}.0/{dst}:");
                        for l in tail.iter().rev() {
                            println!("  {l}");
                        }
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => fail(e),
            }
        }
        "list" => {
            let cfg = match load_config() {
                Ok(c) => c,
                Err(e) => return fail(e),
            };
            let intervals: Vec<String> = if let Some(iv) = rest.first() {
                vec![iv.clone()]
            } else {
                INTERVALS.iter().map(|s| s.to_string()).collect()
            };
            for iv in &intervals {
                let snaps = list_snapshots(&cfg.snapshot_root, iv);
                if snaps.is_empty() {
                    continue;
                }
                println!("{iv}:");
                for (slot, path) in snaps {
                    println!("  {iv}.{slot}  {}", path.display());
                }
            }
            ExitCode::SUCCESS
        }
        "restore" => {
            let (Some(snap), Some(rel), Some(dst)) = (rest.first(), rest.get(1), rest.get(2))
            else {
                return fail("usage: restore <interval.N> <rel-path> <dest>");
            };
            let cfg = match load_config() {
                Ok(c) => c,
                Err(e) => return fail(e),
            };
            // snap like "daily.0" — split interval and slot.
            let Some((iv, slot)) = snap.split_once('.') else {
                return fail("snapshot must look like daily.0");
            };
            let slot: u32 = match slot.parse() {
                Ok(s) => s,
                Err(_) => return fail("bad snapshot slot"),
            };
            // rel is relative to the interval dir; reject traversal.
            if rel.split('/').any(|c| c == "..") {
                return fail("restore path must not contain '..'");
            }
            let src = snapshot_dir(&cfg.snapshot_root, iv, slot).join(rel);
            if !src.exists() {
                return fail(format!("no such path in snapshot: {}", src.display()));
            }
            let dst_path = PathBuf::from(dst);
            let res = if src.is_dir() {
                if let Err(e) = std::fs::create_dir_all(&dst_path) {
                    Err(e)
                } else {
                    // cp -a src/. dst/
                    let prog = std::env::var("SIGMAOS_CP").unwrap_or_else(|_| "cp".into());
                    std::process::Command::new(prog)
                        .args(["-a"])
                        .arg(format!("{}/.", src.display()))
                        .arg(&dst_path)
                        .status()
                        .and_then(|s| {
                            if s.success() {
                                Ok(())
                            } else {
                                Err(std::io::Error::other(format!("cp exited {s}")))
                            }
                        })
                }
            } else {
                fs_err_copy(&src, &dst_path)
            };
            match res {
                Ok(()) => {
                    println!("restored {} -> {}", src.display(), dst_path.display());
                    ExitCode::SUCCESS
                }
                Err(e) => fail(format!("restore failed: {e}")),
            }
        }
        _ => usage(),
    }
}

fn fs_err_copy(src: &Path, dst: &Path) -> std::io::Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(src, dst).map(|_| ())
}
