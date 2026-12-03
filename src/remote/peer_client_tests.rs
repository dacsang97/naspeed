//! Peer client against real and scripted peers: wire compression and its
//! negotiation with older peers, verification of what arrives, and the
//! bounded waits that keep a slow peer from stalling a build.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::*;
use crate::config::CowMode;
use crate::remote::peer_server::{self, ServeOptions};
use crate::store::ENTRY_VERSION;

/// Compressible object bytes (rlib-like text), `n` long.
fn object_bytes(n: usize) -> Vec<u8> {
    let line = b"pub fn add(a: u32, b: u32) -> u32 { a + b }\n";
    (0..n).map(|i| line[i % line.len()]).collect()
}

struct Fixture {
    _dir: tempfile::TempDir,
    store: Store,
    tier1: String,
    key: String,
    object: Vec<u8>,
    manifest: Manifest,
    entry: Entry,
}

fn fixture(object: Vec<u8>, compile_ms: u64) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("store"), CowMode::Copy).unwrap();
    let tier1 = "1".repeat(64);
    let key = "2".repeat(64);
    let hash = blake3::hash(&object).to_hex().to_string();
    let entry = Entry {
        version: ENTRY_VERSION,
        key: key.clone(),
        tier1: tier1.clone(),
        crate_name: "x".into(),
        outputs: vec![OutputFile {
            name: "libx-1.rlib".into(),
            object: hash,
            size: object.len() as u64,
            mode: 0o644,
        }],
        dep_info: None,
        stdout: String::new(),
        stderr: String::new(),
        created: 0,
        texts: Vec::new(),
        symlinks: Vec::new(),
        dirs: Vec::new(),
        compile_ms,
    };
    Fixture {
        _dir: dir,
        store,
        tier1,
        key,
        object,
        manifest: Manifest::default(),
        entry,
    }
}

impl Fixture {
    fn client(&self, peer: &str) -> PeerClient<'_> {
        let mut c = PeerClient::with_peers(&self.store, vec![peer.to_owned()], None).unwrap();
        c.lookup_wait = Some(Duration::from_millis(300));
        c
    }

    fn fetch(&self, client: &PeerClient<'_>) -> Result<Option<String>, RemoteRequired> {
        let key = self.key.clone();
        client.fetch(&self.tier1, &move |_| key.clone())
    }

    fn hash(&self) -> &str {
        &self.entry.outputs[0].object
    }

    /// A peer store holding the entry, its manifest and its object.
    fn peer_store(&self) -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), CowMode::Copy).unwrap();
        let src = dir.path().join("src.bin");
        std::fs::write(&src, &self.object).unwrap();
        store.ingest_object(&src).unwrap();
        store.write_manifest(&self.tier1, &self.manifest).unwrap();
        store.write_entry(&self.entry).unwrap();
        (dir, store)
    }

    fn has_entry(&self) -> bool {
        self.store.read_entry(&self.key).is_some()
    }
}

/// One scripted response: extra headers, body, and an optional delay
/// before each 1 KiB of the body.
#[derive(Clone, Default)]
struct Reply {
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    trickle: Option<Duration>,
}

/// A minimal HTTP/1.1 peer answering fixed paths (404 for the rest); it
/// ignores every request header, like a peer that predates compression.
fn scripted_peer(routes: HashMap<String, Reply>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let routes = Arc::new(routes);
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let routes = routes.clone();
            std::thread::spawn(move || serve_conn(conn, &routes));
        }
    });
    url
}

fn serve_conn(mut conn: TcpStream, routes: &HashMap<String, Reply>) {
    loop {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            match conn.read(&mut byte) {
                Ok(1) => head.push(byte[0]),
                _ => return,
            }
        }
        let head = String::from_utf8_lossy(&head);
        let mut parts = head.split_whitespace();
        let method = parts.next().unwrap_or("");
        let path = parts.next().unwrap_or("");
        let reply = routes.get(path);
        let (status, reply) = match reply {
            Some(r) => ("200 OK", r.clone()),
            None => ("404 Not Found", Reply::default()),
        };
        let mut out = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\n",
            reply.body.len()
        );
        for (k, v) in &reply.headers {
            out.push_str(&format!("{k}: {v}\r\n"));
        }
        out.push_str("\r\n");
        if conn.write_all(out.as_bytes()).is_err() {
            return;
        }
        if method != "HEAD" {
            for chunk in reply.body.chunks(1024) {
                if let Some(d) = reply.trickle {
                    std::thread::sleep(d);
                }
                if conn.write_all(chunk).is_err() {
                    return;
                }
            }
        }
    }
}

fn json_reply<T: serde::Serialize>(v: &T) -> Reply {
    Reply {
        body: serde_json::to_vec(v).unwrap(),
        ..Reply::default()
    }
}

fn routes_for(f: &Fixture, object: Reply) -> HashMap<String, Reply> {
    HashMap::from([
        (
            format!("/v1/manifests/{}", f.tier1),
            json_reply(&f.manifest),
        ),
        (format!("/v1/entries/{}", f.key), json_reply(&f.entry)),
        (format!("/v1/objects/{}", f.hash()), object),
    ])
}

fn serve_store(store: Store) -> peer_server::RunningServer {
    peer_server::start(
        store,
        ServeOptions {
            listen: "127.0.0.1:0".parse().unwrap(),
            token: None,
            allow_push: true,
        },
    )
    .unwrap()
}

/// A peer in front of `server` that drops its first connection unanswered
/// and forwards every later one.
fn flaky_peer(server: peer_server::RunningServer) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let backend = server.addr;
        let _server = server;
        for (i, conn) in listener.incoming().flatten().enumerate() {
            if i == 0 {
                drop(conn);
                continue;
            }
            let Ok(upstream) = TcpStream::connect(backend) else {
                continue;
            };
            let (mut a, mut b) = (conn.try_clone().unwrap(), upstream.try_clone().unwrap());
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut a, &mut b);
                let _ = b.shutdown(std::net::Shutdown::Write);
            });
            let (mut a, mut b) = (upstream, conn);
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut a, &mut b);
                let _ = b.shutdown(std::net::Shutdown::Write);
            });
        }
    });
    url
}

#[test]
fn compressed_fetch_round_trips_and_saves_wire_bytes() {
    let f = fixture(object_bytes(2 << 20), 1000);
    let (_peer_dir, peer_store) = f.peer_store();
    let server = serve_store(peer_store);
    let url = format!("http://{}", server.addr);
    let client = f.client(&url);
    let wire = client
        .download_object(&url, f.hash(), f.object.len() as u64, None)
        .unwrap();
    assert!(
        wire * 4 < f.object.len() as u64,
        "{wire} wire bytes for {}",
        f.object.len()
    );
    assert_eq!(
        std::fs::read(f.store.object_path(f.hash())).unwrap(),
        f.object
    );
    assert_eq!(f.fetch(&client).unwrap().as_deref(), Some(f.key.as_str()));
    assert!(f.has_entry());
    server.stop();
}

#[test]
fn new_server_sends_raw_bytes_to_a_client_that_does_not_ask_for_zstd() {
    let f = fixture(object_bytes(64 << 10), 0);
    let (_peer_dir, peer_store) = f.peer_store();
    let server = serve_store(peer_store);
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();
    let url = format!("http://{}/v1/objects/{}", server.addr, f.hash());
    // What an older naspeed sends: no Accept-Encoding of its own (ureq's
    // default is gzip, which the server never uses).
    let mut resp = agent.get(&url).call().unwrap();
    assert!(resp.headers().get("content-encoding").is_none());
    assert_eq!(resp.body_mut().read_to_vec().unwrap(), f.object);
    let mut resp = agent
        .get(&url)
        .header("Accept-Encoding", "gzip, zstd;q=1.0")
        .call()
        .unwrap();
    assert_eq!(resp.headers().get("content-encoding").unwrap(), "zstd");
    let body = resp.body_mut().read_to_vec().unwrap();
    assert_eq!(zstd::stream::decode_all(&body[..]).unwrap(), f.object);
    server.stop();
}

#[test]
fn old_peer_without_compression_still_fills_the_store() {
    let f = fixture(object_bytes(256 << 10), 0);
    let raw = Reply {
        body: f.object.clone(),
        ..Reply::default()
    };
    let url = scripted_peer(routes_for(&f, raw));
    let client = f.client(&url);
    assert_eq!(f.fetch(&client).unwrap().as_deref(), Some(f.key.as_str()));
    assert_eq!(
        std::fs::read(f.store.object_path(f.hash())).unwrap(),
        f.object
    );
}

#[test]
fn compressed_body_of_other_content_is_rejected() {
    let f = fixture(object_bytes(256 << 10), 0);
    let mut other = f.object.clone();
    other[1000] ^= 1;
    let bad = Reply {
        headers: vec![("Content-Encoding".into(), "zstd".into())],
        body: zstd::stream::encode_all(&other[..], 1).unwrap(),
        trickle: None,
    };
    let url = scripted_peer(routes_for(&f, bad));
    let client = f.client(&url);
    assert_eq!(f.fetch(&client).unwrap(), None);
    assert!(!f.has_entry());
    assert!(!f.store.object_path(f.hash()).exists());
    // Bad data is not an outage.
    assert!(!client.is_down(&url));

    let garbage = Reply {
        headers: vec![("Content-Encoding".into(), "zstd".into())],
        body: b"definitely not a zstd frame, just bytes".to_vec(),
        trickle: None,
    };
    let url = scripted_peer(routes_for(&f, garbage));
    let client = f.client(&url);
    assert_eq!(f.fetch(&client).unwrap(), None);
    assert!(!f.has_entry());
}

#[test]
fn stalled_lookup_gives_up_within_the_wait() {
    let f = fixture(object_bytes(1024), 0);
    // Accepts connections and never answers.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let held: Vec<_> = listener.incoming().flatten().collect();
        drop(held);
    });
    let client = f.client(&url);
    let started = Instant::now();
    assert_eq!(f.fetch(&client).unwrap(), None);
    let took = started.elapsed();
    assert!(took < Duration::from_secs(3), "lookup took {took:?}");
    // One slow lookup is not an outage.
    assert!(!client.is_down(&url));
    for _ in 1..DOWN_AFTER {
        assert_eq!(f.fetch(&client).unwrap(), None);
    }
    // A peer that keeps failing is skipped for a while by every wrapper
    // instead of each waiting again.
    assert!(client.is_down(&url));
    let started = Instant::now();
    assert_eq!(f.fetch(&client).unwrap(), None);
    assert!(started.elapsed() < Duration::from_millis(100));
}

#[test]
fn an_answer_resets_the_failure_count() {
    let f = fixture(object_bytes(1024), 0);
    let refused = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };
    let client = f.client(&refused);
    for _ in 1..DOWN_AFTER {
        assert_eq!(f.fetch(&client).unwrap(), None);
    }
    assert!(!client.is_down(&refused));
    client.record_answer(&refused);
    assert_eq!(f.fetch(&client).unwrap(), None);
    assert!(!client.is_down(&refused), "the run of failures was broken");
}

#[test]
fn slow_download_falls_back_without_marking_the_peer_down() {
    let f = fixture(object_bytes(1 << 20), 0);
    let slow = Reply {
        body: f.object.clone(),
        trickle: Some(Duration::from_millis(20)),
        ..Reply::default()
    };
    let url = scripted_peer(routes_for(&f, slow));
    let mut client = f.client(&url);
    client.min_fetch_budget = Some(Duration::from_millis(400));
    let started = Instant::now();
    assert_eq!(f.fetch(&client).unwrap(), None);
    let took = started.elapsed();
    assert!(took < Duration::from_secs(2), "slow fetch took {took:?}");
    assert!(!f.has_entry());
    assert!(!f.store.object_path(f.hash()).exists());
    assert!(!client.is_down(&url), "slow is not down");
    let tmp_left = std::fs::read_dir(f.store.tmp_dir())
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with("peer."));
    assert!(!tmp_left, "partial download left in tmp/");
}

#[test]
fn required_mode_fails_instead_of_falling_back() {
    let f = fixture(object_bytes(1024), 0);
    // A port nobody listens on: connection refused.
    let url = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };
    let mut client = f.client(&url);
    client.required = true;
    client.lookup_wait = None;
    let err = f.fetch(&client).unwrap_err();
    assert!(err.to_string().contains("remote cache required"), "{err}");
    assert!(!client.is_down(&url), "required mode leaves no down marker");
    // A marker another (non-required) wrapper left does not skip the peer:
    // it is asked again, so a peer that is back serves the next compile.
    client.mark_down(&url);
    assert!(f.fetch(&client).is_err(), "asked again, and still refused");

    // A peer that failed once and answers on the retry is a hit.
    let (_peer_dir, peer_store) = f.peer_store();
    let flaky = flaky_peer(serve_store(peer_store));
    let mut client = f.client(&flaky);
    client.required = true;
    client.lookup_wait = None;
    assert_eq!(f.fetch(&client).unwrap(), Some(f.key.clone()));

    // A clean miss is not a failure, even when required.
    let url = scripted_peer(HashMap::new());
    let mut client = f.client(&url);
    client.required = true;
    assert_eq!(f.fetch(&client).unwrap(), None);
}

#[test]
fn push_compresses_only_for_peers_that_list_zstd() {
    let f = fixture(object_bytes(512 << 10), 0);
    // The pushing side owns the entry.
    let src = f.store.root.join("o.bin");
    std::fs::write(&src, &f.object).unwrap();
    f.store.ingest_object(&src).unwrap();
    f.store.write_manifest(&f.tier1, &f.manifest).unwrap();
    f.store.write_entry(&f.entry).unwrap();

    let vps = tempfile::tempdir().unwrap();
    let server = serve_store(Store::open(vps.path(), CowMode::Copy).unwrap());
    let url = format!("http://{}", server.addr);
    let client = f.client(&url);
    assert!(client.accepts_zstd(&url));
    assert_eq!(
        client.push_entry(&url, &f.entry).unwrap(),
        Some(f.object.len() as u64)
    );
    let pushed = Store::open(vps.path(), CowMode::Copy).unwrap();
    assert_eq!(
        std::fs::read(pushed.object_path(f.hash())).unwrap(),
        f.object
    );
    assert!(pushed.read_entry(&f.key).is_some());
    server.stop();

    // An older peer: no `encodings` in /v1/info.
    let old = scripted_peer(HashMap::from([(
        "/v1/info".to_owned(),
        json_reply(&serde_json::json!({"naspeed": "0.13.0", "push": true})),
    )]));
    assert!(!f.client(&old).accepts_zstd(&old));
}

#[test]
fn budget_follows_compile_time_with_a_floor() {
    let f = fixture(object_bytes(10), 30_000);
    let floor = Duration::from_secs(2);
    assert_eq!(
        fetch_budget(&f.entry, 1 << 30, floor),
        Duration::from_secs(30)
    );
    let mut e = f.entry.clone();
    e.compile_ms = 0;
    assert_eq!(fetch_budget(&e, 1 << 20, floor), floor);
    assert_eq!(fetch_budget(&e, 200 << 20, floor), Duration::from_secs(10));
}
