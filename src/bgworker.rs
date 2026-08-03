use moonlink_service::{start_with_config, ServiceConfig};
use pgrx::bgworkers::{
    BackgroundWorker, BackgroundWorkerBuilder, BgWorkerStartTime, SignalWakeFlags,
};
use pgrx::prelude::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// How long the moonlink service gets to shut down gracefully after SIGTERM
/// before the watchdog force-exits the worker. Keep this comfortably below
/// pg_ctl's default -t 60 so a wedged service never turns a fast shutdown
/// into a pg_ctl timeout + orphaned worker holding shared memory.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

pub(crate) fn init() {
    // pg_mooncake.enable_bgworker GUC toggle. When off, skip registration
    // so the moonlink bgworker never starts. Mirror tables won't work, but
    // pg_duckdb-only queries still do. Takes effect on PG restart (the GUC
    // is Postmaster context — RegisterBackgroundWorker is only legal here).
    if !crate::guc::ENABLE_BGWORKER.get() {
        return;
    }
    BackgroundWorkerBuilder::new("moonlink")
        .set_library("pg_mooncake")
        .set_function("moonlink_main")
        .enable_shmem_access(None)
        .set_start_time(BgWorkerStartTime::ConsistentState)
        .set_restart_time(Some(Duration::from_secs(15)))
        .load();
}

/// Guarantee the worker exits after SIGTERM even if the tokio runtime cannot
/// drain: moonlink's graceful path only aborts its API servers, so any task
/// stuck in a non-cancellable blocking call (e.g. a wedged replication or
/// flush task) previously hung runtime drop forever. The postmaster's fast
/// shutdown then timed out and left an orphan worker attached to shared
/// memory, blocking the next start. The watchdog observes SIGTERM through
/// signal-hook-registry (the same registry tokio's signal stream uses, so
/// both see the signal) and force-exits after a grace period. Exiting is
/// safe here: the worker holds no Postgres state that outlives it, and the
/// kernel reclaims everything a wedged task might hold.
fn spawn_sigterm_watchdog() {
    let term = Arc::new(AtomicBool::new(false));
    let quit = Arc::new(AtomicBool::new(false));
    // Safety: the handlers only perform an atomic store, which is
    // async-signal-safe.
    let term_flag = term.clone();
    unsafe {
        signal_hook_registry::register(libc::SIGTERM, move || {
            term_flag.store(true, Ordering::SeqCst);
        })
    }
    .expect("failed to register SIGTERM watchdog handler");
    let quit_flag = quit.clone();
    unsafe {
        signal_hook_registry::register(libc::SIGQUIT, move || {
            quit_flag.store(true, Ordering::SeqCst);
        })
    }
    .expect("failed to register SIGQUIT watchdog handler");

    std::thread::spawn(move || {
        loop {
            // Immediate shutdown (postmaster crash recovery / pg_ctl -m
            // immediate): children must exit right away, no grace.
            if quit.load(Ordering::SeqCst) {
                std::process::exit(2);
            }
            if term.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let deadline = std::time::Instant::now() + SHUTDOWN_GRACE;
        while std::time::Instant::now() < deadline {
            if quit.load(Ordering::SeqCst) {
                std::process::exit(2);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        // Still alive: the graceful path is stuck. Force the exit the
        // postmaster is waiting for.
        eprintln!(
            "moonlink bgworker: graceful shutdown did not finish within {:?} after SIGTERM; force exiting",
            SHUTDOWN_GRACE
        );
        std::process::exit(0);
    });
}

#[pg_guard]
#[no_mangle]
extern "C-unwind" fn moonlink_main(_arg: pg_sys::Datum) {
    std::env::set_var("RUST_BACKTRACE", "1");
    BackgroundWorker::attach_signal_handlers(SignalWakeFlags::SIGTERM);
    spawn_sigterm_watchdog();
    start();
}

pub fn start() {
    let config = ServiceConfig {
        base_path: "pg_mooncake".to_owned(),
        data_server_uri: None,
        rest_api_port: None,
        otel_ingestion_api_port: None,
        tcp_port: None,
        log_directory: None,
        otel_export_target: None,
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to build moonlink tokio runtime");
    let result = runtime.block_on(start_with_config(config));
    // Don't wait forever for tasks that never reach a cancellation point;
    // leaked tasks die with the process right after this function returns.
    runtime.shutdown_timeout(Duration::from_secs(5));
    result.unwrap();
}
