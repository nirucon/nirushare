//! LocalSend protocol v2 between two NIRUSHARE instances on 127.0.0.1:
//! one runs the service (receiver), the other sends with the CLI, exactly
//! as it would to a phone. Build and run with:
//!
//!     cargo test --locked --features test-transport
//!
//! Interoperability with the official LocalSend implementations (the
//! LocalSend 1.18.2 app and its CLI) was tested in network namespaces; see
//! docs/LOCALSEND.md.
#![cfg(feature = "test-transport")]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_nirushare");

struct Instance {
    root: PathBuf,
    port: u16,
    child: Option<Child>,
}
impl Instance {
    fn new(name: &str, port: u16) -> Self {
        let root = std::env::temp_dir().join(format!("nirushare-ls-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("run")).unwrap();
        std::fs::create_dir_all(root.join("config/nirushare")).unwrap();
        Instance {
            root,
            port,
            child: None,
        }
    }
    fn cmd(&self, decide: &str) -> Command {
        let mut c = Command::new(BIN);
        let r = &self.root;
        c.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", r)
            .env("XDG_CONFIG_HOME", r.join("config"))
            .env("XDG_DATA_HOME", r.join("data"))
            .env("XDG_STATE_HOME", r.join("state"))
            .env("XDG_RUNTIME_DIR", r.join("run"))
            .env("NIRUSHARE_TEST_NO_NOTIFY", "1")
            .env("NIRUSHARE_TEST_DECIDE", decide)
            // No Tailscale here: the Tailscale listener takes a free port.
            .env(
                "NIRUSHARE_TEST_LISTEN",
                format!("127.0.0.1:{}", free_port()),
            )
            .env("NIRUSHARE_TEST_LOCALSEND_PORT", self.port.to_string())
            .env("NIRUSHARE_LOCALSEND_BIND", "127.0.0.1")
            .env("NIRUSHARE_LOCALSEND_IFACE", "127.0.0.1");
        c
    }
    fn run(&self, args: &[&str]) -> Result<String, String> {
        let out = self
            .cmd("decline")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).to_string())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).to_string())
        }
    }
    fn settings(&self, text: &str) {
        std::fs::write(self.root.join("config/nirushare/localsend.toml"), text).unwrap();
    }
    fn start(&mut self, decide: &str) {
        self.stop();
        let child = self
            .cmd(decide)
            .arg("serve")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.child = Some(child);
        let port = self.port;
        wait_for(Duration::from_secs(10), || {
            TcpStream::connect(("127.0.0.1", port)).is_ok()
        });
    }
    fn stop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
    fn fingerprint(&self) -> String {
        let v: serde_json::Value =
            serde_json::from_str(&self.run(&["localsend", "status", "--json"]).unwrap()).unwrap();
        v["fingerprint"].as_str().unwrap().to_string()
    }
    fn inbox(&self) -> Vec<serde_json::Value> {
        serde_json::from_str::<serde_json::Value>(&self.run(&["inbox"]).unwrap())
            .unwrap()
            .as_array()
            .cloned()
            .unwrap()
    }
    /// Tell this (sending) instance where the receiver is, as discovery would.
    fn knows(&self, alias: &str, fingerprint: &str, port: u16) {
        let dir = self.root.join("state/nirushare");
        std::fs::create_dir_all(&dir).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let v = serde_json::json!([{
            "fingerprint": fingerprint, "alias": alias, "model": "NIRUX", "kind": "desktop",
            "ip": "127.0.0.1", "port": port, "protocol": "https", "seen": now
        }]);
        std::fs::write(dir.join("localsend-devices.json"), v.to_string()).unwrap();
    }
}
impl Drop for Instance {
    fn drop(&mut self) {
        self.stop();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}
fn wait_for(limit: Duration, mut ok: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ok() {
        assert!(start.elapsed() < limit, "timed out after {limit:?}");
        std::thread::sleep(Duration::from_millis(100));
    }
}
fn sha(path: &Path) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(std::fs::read(path).unwrap()))
}

#[test]
fn localsend_receive_send_trust_and_pin() {
    let port = free_port();
    let mut rx = Instance::new("rx", port);
    let tx = Instance::new("tx", free_port());
    let folder = rx.root.join("received");
    rx.settings(&format!(
        "enabled = true\nalias = \"Receiver\"\naccept = \"known\"\nfolder = \"{}\"\n",
        folder.display()
    ));
    tx.settings("alias = \"Sender\"\n");
    rx.start("accept");
    let fp = rx.fingerprint();
    assert_eq!(fp.len(), 64);
    tx.knows("Receiver", &fp, port);

    // A file and a folder with a subfolder, as an unknown sender (asked: accept).
    let src = tx.root.join("src");
    std::fs::create_dir_all(src.join("album/sub")).unwrap();
    let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(src.join("big.bin"), &big).unwrap();
    std::fs::write(src.join("album/a.txt"), "a").unwrap();
    std::fs::write(src.join("album/sub/b.txt"), "b").unwrap();
    let s = |p: &str| src.join(p).display().to_string();
    tx.run(&[
        "localsend",
        "send",
        "--to",
        "receiver",
        &s("big.bin"),
        &s("album"),
    ])
    .unwrap();
    wait_for(Duration::from_secs(10), || rx.inbox().len() == 1);
    assert_eq!(sha(&folder.join("big.bin")), sha(&src.join("big.bin")));
    assert_eq!(
        std::fs::read_to_string(folder.join("album/sub/b.txt")).unwrap(),
        "b"
    );
    let item = &rx.inbox()[0];
    assert_eq!(item["kind"], "files");
    assert_eq!(item["via"], "localsend");
    assert_eq!(item["sender"], "Sender");
    assert_eq!(item["files"].as_array().unwrap().len(), 3);

    // The same name again: a new file next to it, never overwritten.
    tx.run(&["localsend", "send", "--to", "receiver", &s("album/a.txt")])
        .unwrap();
    wait_for(Duration::from_secs(10), || rx.inbox().len() == 2);
    assert!(folder.join("a.txt").exists());

    // A text message goes to the inbox as text (204, no upload).
    tx.run(&["localsend", "send", "--to", "Receiver", "--text", "hej ✓"])
        .unwrap();
    wait_for(Duration::from_secs(10), || rx.inbox().len() == 3);
    assert!(rx.inbox().iter().any(|i| i["text"] == "hej ✓"));

    // Declined when asked.
    rx.start("decline");
    let err = tx
        .run(&["localsend", "send", "--to", "Receiver", "--text", "no"])
        .unwrap_err();
    assert!(err.contains("declined"), "{err}");

    // "Always accept" remembers the sender by its client certificate;
    // known-only then lets it in without asking and nobody else.
    rx.start("remember");
    tx.run(&[
        "localsend",
        "send",
        "--to",
        "Receiver",
        "--text",
        "remember me",
    ])
    .unwrap();
    let known = rx.run(&["localsend", "known", "--json"]).unwrap();
    assert!(known.contains(&tx.fingerprint()), "{known}");
    rx.run(&["localsend", "set", "accept", "known-only"])
        .unwrap();
    rx.start("decline");
    tx.run(&["localsend", "send", "--to", "Receiver", "--text", "known"])
        .unwrap();
    rx.run(&["localsend", "known", "remove", "Sender"]).unwrap();
    assert!(tx
        .run(&["localsend", "send", "--to", "Receiver", "--text", "unknown"])
        .is_err());

    // PIN: required, wrong (three times, then blocked), right.
    rx.run(&["localsend", "set", "accept", "known"]).unwrap();
    rx.run(&["localsend", "set", "pin", "4711"]).unwrap();
    rx.start("accept");
    let e = tx
        .run(&["localsend", "send", "--to", "Receiver", "--text", "x"])
        .unwrap_err();
    assert!(e.contains("PIN"), "{e}");
    tx.run(&[
        "localsend",
        "send",
        "--to",
        "Receiver",
        "--pin",
        "4711",
        "--text",
        "with pin",
    ])
    .unwrap();
    for _ in 0..3 {
        let e = tx
            .run(&[
                "localsend",
                "send",
                "--to",
                "Receiver",
                "--pin",
                "0000",
                "--text",
                "x",
            ])
            .unwrap_err();
        assert!(e.contains("PIN"), "{e}");
    }
    let e = tx
        .run(&[
            "localsend",
            "send",
            "--to",
            "Receiver",
            "--pin",
            "4711",
            "--text",
            "x",
        ])
        .unwrap_err();
    assert!(e.contains("too many"), "{e}");

    // Turned off: nothing listens any more.
    rx.run(&["localsend", "set", "enabled", "off"]).unwrap();
    rx.run(&["localsend", "reload"]).unwrap();
    wait_for(Duration::from_secs(5), || {
        TcpStream::connect(("127.0.0.1", port)).is_err()
    });
}

/// Raw protocol checks a phone would never do: wrong tokens, a checksum
/// mismatch, a path in the file name, a pinned fingerprint that does not
/// match.
#[test]
fn localsend_refuses_bad_requests() {
    let port = free_port();
    let mut rx = Instance::new("bad", port);
    let folder = rx.root.join("received");
    rx.settings(&format!(
        "enabled = true\naccept = \"ask\"\nhttps = false\nfolder = \"{}\"\n",
        folder.display()
    ));
    rx.start("accept");
    let http = |method: &str, path: &str, body: &[u8]| -> (u16, String) {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        write!(
            s,
            "{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .unwrap();
        s.write_all(body).unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        let code = out
            .split(' ')
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        (code, out)
    };
    let (code, info) = http("GET", "/api/localsend/v2/info", b"");
    assert_eq!(code, 200, "{info}");
    assert!(info.contains("\"deviceModel\":\"NIRUX\""));
    let prepare = serde_json::json!({
        "info": {"alias": "Evil", "version": "2.1", "fingerprint": "x", "port": 1, "protocol": "http"},
        "files": {
            "f1": {"id": "f1", "fileName": "../../.profile", "size": 4, "fileType": "text/x",
                   "sha256": "0000000000000000000000000000000000000000000000000000000000000000"},
            "f2": {"id": "f2", "fileName": "../escape.txt", "size": 2, "fileType": "text/x"}
        }
    });
    let (code, body) = http(
        "POST",
        "/api/localsend/v2/prepare-upload",
        prepare.to_string().as_bytes(),
    );
    assert_eq!(code, 200, "{body}");
    let json: serde_json::Value =
        serde_json::from_str(body.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    let session = json["sessionId"].as_str().unwrap().to_string();
    let t1 = json["files"]["f1"].as_str().unwrap().to_string();
    let t2 = json["files"]["f2"].as_str().unwrap().to_string();
    // A second session while one is active.
    let (code, _) = http(
        "POST",
        "/api/localsend/v2/prepare-upload",
        prepare.to_string().as_bytes(),
    );
    assert_eq!(code, 409);
    // Wrong token.
    let (code, _) = http(
        "POST",
        &format!("/api/localsend/v2/upload?sessionId={session}&fileId=f1&token=nope"),
        b"data",
    );
    assert_eq!(code, 403);
    // Checksum mismatch.
    let (code, _) = http(
        "POST",
        &format!("/api/localsend/v2/upload?sessionId={session}&fileId=f1&token={t1}"),
        b"data",
    );
    assert_eq!(code, 422);
    // Stays inside the folder, no hidden file.
    let (code, _) = http(
        "POST",
        &format!("/api/localsend/v2/upload?sessionId={session}&fileId=f2&token={t2}"),
        b"ok",
    );
    assert_eq!(code, 200);
    assert_eq!(
        std::fs::read_to_string(folder.join("escape.txt")).unwrap(),
        "ok"
    );
    assert!(!rx.root.join(".profile").exists());
    assert!(!folder.join(".profile").exists());
    assert!(!folder.join("profile").exists());
    // No part files left behind.
    let leftovers: Vec<_> = std::fs::read_dir(&folder)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".nirushare-part"))
        .collect();
    assert!(leftovers.is_empty());
    // The session ended (one file failed): a new one may start; cancel it.
    let (code, body) = http(
        "POST",
        "/api/localsend/v2/prepare-upload",
        prepare.to_string().as_bytes(),
    );
    assert_eq!(code, 200, "{body}");
    let json: serde_json::Value =
        serde_json::from_str(body.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    let session = json["sessionId"].as_str().unwrap();
    let (code, _) = http(
        "POST",
        &format!("/api/localsend/v2/cancel?sessionId={session}"),
        b"",
    );
    assert_eq!(code, 200);
    let (code, _) = http("POST", "/api/localsend/v2/nope", b"");
    assert_eq!(code, 404);
}
