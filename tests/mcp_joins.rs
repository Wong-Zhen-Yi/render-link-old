//! Exercise real stdio clients against a private, simulated guard journal.
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};

struct Client {
    child: Child,
    replies: mpsc::Receiver<Value>,
}

impl Client {
    fn start(home: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rl"))
            .arg("mcp")
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("RENDER_LINK_TAILSCALE_BIN", home.join("no-tailscale"))
            .env("RENDER_LINK_SSH_BIN", home.join("no-ssh"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, replies) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if tx
                    .send(serde_json::from_str(&line.unwrap()).unwrap())
                    .is_err()
                {
                    break;
                }
            }
        });
        Self { child, replies }
    }

    fn send(&mut self, request: Value) {
        writeln!(self.child.stdin.as_mut().unwrap(), "{request}").unwrap();
    }

    fn next(&self) -> Value {
        self.replies.recv_timeout(Duration::from_secs(6)).unwrap()
    }

    fn initialize(&mut self) {
        self.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}));
        assert_eq!(self.next()["result"]["capabilities"]["logging"], json!({}));
        self.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        self.send(json!({"jsonrpc":"2.0","id":2,"method":"ping"}));
        assert_eq!(self.next()["id"], 2);
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

#[test]
fn independent_live_notices_and_stateless_replay() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".cache/render-link");
    std::fs::create_dir_all(&dir).unwrap();
    let leader = std::fs::File::create(dir.join("pool-survey.lock")).unwrap();
    leader.lock().unwrap();
    let publish = |id: u64| {
        let joins: Vec<_> = (1..=id)
            .map(|n| json!({"id":n,"observed_ms":123,"device":format!("pc-{n}"),"configured":true}))
            .collect();
        let mut file = tempfile::NamedTempFile::new_in(&dir).unwrap();
        serde_json::to_writer(
            &mut file,
            &json!({"initialized":true,"known":{},"joins":joins}),
        )
        .unwrap();
        file.persist(dir.join("pool-joins.json")).unwrap();
    };
    publish(1);
    let mut a = Client::start(home.path());
    let mut b = Client::start(home.path());
    a.initialize();
    // Re-initializing a transport must not create two notification streams.
    a.initialize();
    b.initialize();
    let mut stateless = Client::start(home.path());
    let wait = json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{
        "name":"pool_joins","arguments":{"after":1,"timeout_seconds":5},
        "_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}
    }});
    stateless.send(wait.clone());
    publish(2);
    for client in [&a, &b] {
        let notice = client.next();
        assert_eq!(notice["method"], "notifications/message");
        assert_eq!(notice["params"]["data"]["event"], "pool_joined");
        assert_eq!(notice["params"]["data"]["join"]["device"], "pc-2");
    }
    let replay = stateless.next();
    assert_eq!(replay["result"]["resultType"], "complete");
    let changes: Value =
        serde_json::from_str(replay["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(changes["cursor"], 2);
    assert_eq!(changes["joins"].as_array().unwrap().len(), 1);
    b.send(
        json!({"jsonrpc":"2.0","id":4,"method":"logging/setLevel","params":{"level":"warning"}}),
    );
    assert_eq!(b.next()["result"], json!({}));
    publish(3);
    assert_eq!(a.next()["params"]["data"]["join"]["id"], 3);
    b.send(json!({"jsonrpc":"2.0","id":5,"method":"ping"}));
    assert_eq!(b.next()["id"], 5);
    let mut reconnected = Client::start(home.path());
    reconnected.initialize();
    reconnected.send(wait);
    let reply = reconnected.next();
    let changes: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(changes["cursor"], 3);
    assert_eq!(changes["joins"].as_array().unwrap().len(), 2);
}
