//! Background authenticated TCP save-sync listener for `coop-server`.
//!
//! Runs on a dedicated OS thread bound to the exact same `ip:port` as the UDP
//! game server so `30 Hz` UDP simulation ticks are never delayed by disk or
//! `~1.6 MiB` TCP campaign save transfers.

use std::io;
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use coop_proto::save_sync::{SaveBundleInfo, pack_saves_dir, serve_save_sync_conn};

pub fn spawn_save_sync_listener(
    bind: SocketAddr,
    secret: String,
    save_dir: Option<PathBuf>,
    stop: &'static AtomicBool,
) -> Option<JoinHandle<()>> {
    if bind.port() == 0 {
        return None;
    }
    let listener = match TcpListener::bind(bind) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[coop-server] save-sync TCP listener on {bind} unavailable ({e}); UDP server unaffected");
            return None;
        }
    };
    if let Err(e) = listener.set_nonblocking(true) {
        eprintln!("[coop-server] save-sync nonblocking failed ({e})");
        return None;
    }

    if let Some(dir) = &save_dir {
        eprintln!("[coop-server] save-sync TCP ready on {bind} (host saves dir: {})", dir.display());
    } else {
        eprintln!("[coop-server] save-sync TCP ready on {bind} (accepting uploaded host save)");
    }

    let uploaded: Arc<Mutex<Option<SaveBundleInfo>>> = Arc::new(Mutex::new(None));
    thread::Builder::new()
        .name("save-sync-tcp".into())
        .spawn(move || {
            let mut nonce_seq = 1u64;
            while !stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, peer)) => {
                        nonce_seq = nonce_seq.wrapping_add(1);
                        let uploaded_get = Arc::clone(&uploaded);
                        let uploaded_put = Arc::clone(&uploaded);
                        let dir_clone = save_dir.clone();
                        let res = serve_save_sync_conn(
                            stream,
                            &secret,
                            nonce_seq,
                            move || {
                                if let Some(b) = uploaded_get.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                                    return Some(b);
                                }
                                dir_clone.as_deref().and_then(|d| pack_saves_dir(d).ok())
                            },
                            move |bundle| {
                                eprintln!(
                                    "[coop-server] stored uploaded host save from {peer} ({} files, {} KiB, hash {})",
                                    bundle.file_count,
                                    bundle.payload_bytes / 1024,
                                    &bundle.digest_hex[..12]
                                );
                                *uploaded_put.lock().unwrap_or_else(|e| e.into_inner()) = Some(bundle);
                                Ok(())
                            },
                        );
                        if let Err(e) = res
                            && e.kind() != io::ErrorKind::UnexpectedEof
                        {
                            eprintln!("[coop-server] save-sync request from {peer}: {e}");
                        }
                    }
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(80));
                    }
                    Err(_) => {
                        thread::sleep(Duration::from_millis(150));
                    }
                }
            }
        })
        .ok()
}
