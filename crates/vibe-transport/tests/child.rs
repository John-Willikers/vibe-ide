//! `Client::connect_command` owns its child: dropping the last client
//! kills it, so a closed GUI connection never leaks a `vibed attach` / ssh.

#![cfg(target_os = "linux")] // checks liveness via /proc
use std::time::{Duration, Instant};

use tokio::process::Command;
use vibe_transport::Client;

/// Alive = /proc entry exists and is not a zombie.
fn alive(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        // Field 3 (after the parenthesised comm) is the state.
        Ok(stat) => stat
            .rsplit_once(") ")
            .is_some_and(|(_, rest)| !rest.starts_with('Z')),
        Err(_) => false,
    }
}

#[tokio::test]
async fn dropping_the_last_client_kills_the_child() {
    let dir = tempfile_dir();
    let pid_file = dir.join("pid");
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(format!("echo $$ > {}; exec sleep 30", pid_file.display()));
    let client = Client::connect_command(cmd).await.unwrap();
    let clone = client.clone();

    let deadline = Instant::now() + Duration::from_secs(5);
    let pid: u32 = loop {
        if let Some(pid) = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|s| s.trim().parse().ok())
        {
            break pid;
        }
        assert!(Instant::now() < deadline, "child never wrote its pid");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(alive(pid));

    drop(client);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(alive(pid), "a remaining clone keeps the child alive");

    drop(clone);
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive(pid) {
        assert!(Instant::now() < deadline, "child {pid} survived the client");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn tempfile_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("vibe-transport-child-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
