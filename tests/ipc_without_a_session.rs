//! An application is answered whether or not the agent has a session.
//!
//! Only the session loop used to read what applications asked for, so on a
//! device with no network `mark_valid` and `reboot` waited for a connection
//! that might never come. Marking a boot valid is the one that matters: a
//! device that cannot reach NervesHub must still be able to keep the firmware
//! it just booted.

#![cfg(feature = "sandbox")]

use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use nerves_hub_link_agent::agent::{Agent, Tool};
use nerves_hub_link_agent::config::Config;

#[tokio::test]
async fn commands_are_answered_while_the_server_is_unreachable() {
    let work = scratch("offline");

    // A port nothing listens on: every connect is refused, and the agent
    // spends its time between attempts.
    let closed = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };

    let config = config(&work, closed);
    let socket = config.ipc.socket.clone();
    let tool = Tool::build(&config.update_tool).unwrap();

    let mut agent = Agent::new(config, "agent-test-offline".into(), tool)
        .await
        .unwrap();

    // In this task beside the client, because the agent's future is not
    // `Send` and cannot be spawned.
    tokio::select! {
        _ = agent.run() => panic!("the agent stopped"),
        () = ask(&socket) => {}
    }
}

async fn ask(socket: &Path) {
    let stream = UnixStream::connect(socket).await.unwrap();
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();

    write
        .write_all(b"{\"type\":\"hello\",\"name\":\"test\",\"role\":\"observer\",\"api\":1}\n")
        .await
        .unwrap();
    let welcome = lines.next_line().await.unwrap().unwrap();
    assert!(welcome.contains("welcome"), "{welcome}");

    // `mark_valid` takes no params and `reboot` an optional reason.
    for (id, method, params) in [("1", "mark_valid", ""), ("2", "reboot", ",\"params\":{}")] {
        let request =
            format!("{{\"type\":\"request\",\"id\":\"{id}\",\"method\":\"{method}\"{params}}}\n");
        write.write_all(request.as_bytes()).await.unwrap();

        let answer = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .unwrap_or_else(|_| panic!("{method} was not answered without a session"))
            .unwrap()
            .unwrap();

        // The sandbox marks valid by saying so and reboots by not rebooting,
        // so both succeed and the process is still here afterwards.
        assert!(answer.contains(&format!("\"id\":\"{id}\"")), "{answer}");
        assert!(!answer.contains("\"error\""), "{method}: {answer}");
    }
}

fn config(work: &Path, ws_port: u16) -> Config {
    let toml = format!(
        r#"
[server]
host = "127.0.0.1"
port = {ws_port}
tls = false
reconnect_backoff_secs = [1]

[identity]
product_key = "nhp_test"
product_secret = "test-secret"
identifier = {{ literal = "agent-test-offline" }}

[update_tool]
name = "sandbox"
work_dir = "{work_dir}"
initial_firmware = {{ uuid = "11111111-1111-1111-1111-111111111111", version = "1.0.0", product = "test-product", platform = "sandbox", architecture = "x86_64" }}

[ipc]
socket = "{ipc}"
"#,
        work_dir = work.join("sandbox").display(),
        ipc = work.join("agent.sock").display(),
    );

    toml::from_str(&toml).expect("test config")
}

/// `/tmp`, because a unix socket path has to fit in about a hundred bytes.
fn scratch(name: &str) -> PathBuf {
    let dir = PathBuf::from("/tmp").join("nhla-tests").join(name);

    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("sandbox")).unwrap();

    dir
}
