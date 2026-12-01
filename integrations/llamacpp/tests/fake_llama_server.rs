// Fake llama-server for pylair-llamacpp unit tests: a real binary on a
// real loopback port, compiled per test run with `rustc -O` (the
// fixtures/test-helper pattern). Honours the llama-server argv the
// package passes (--host/--port/--api-key-file/--model/--embeddings/
// --list-devices) and the env knobs below.
//
//   FAKE_LLAMA_EXIT_IF=name    exit 7 at spawn when this exe's file stem
//                              equals name (targets one unit when several
//                              renamed copies of this stub are mapped)
//   FAKE_LLAMA_HANG_IF=name    same gating: bind but never serve (health
//                              timeout)
//   FAKE_LLAMA_DIE_AFTER_MS=n  serve, then exit 7 after n ms (crash)
//   FAKE_LLAMA_DIE_ONCE_FILE=p only die when marker p does not exist yet,
//                              and create it on exit (one crash, then stable)
//   FAKE_LLAMA_HANG_STREAM=1   send one SSE chunk then stall (cancel test)
//   FAKE_LLAMA_RECORD_AUTH=p   append each POST's Authorization header to p
//   FAKE_LLAMA_DEVICES=s       --list-devices prints s (default "(none)")
use std::env;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process;
use std::thread;
use std::time::Duration;

fn arg(name: &str, args: &[String]) -> Option<String> {
    args.windows(2).find(|w| w[0] == name).map(|w| w[1].clone())
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.iter().any(|a| a == "--list-devices") {
        println!(
            "{}",
            env::var("FAKE_LLAMA_DEVICES").unwrap_or_else(|_| "(none)".into())
        );
        return;
    }
    let stem = std::path::Path::new(&args[0])
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    if env::var("FAKE_LLAMA_EXIT_IF").ok().as_deref() == Some(stem.as_str()) {
        eprintln!("fake: refusing to start (FAKE_LLAMA_EXIT_IF={stem})");
        process::exit(7);
    }
    let port: u16 = arg("--port", &args).unwrap().parse().unwrap();
    // The package passes --api-key-file <path>; the key is the first
    // line of that file (llama-server semantics: one key per line).
    let key = arg("--api-key-file", &args)
        .and_then(|f| std::fs::read_to_string(f).ok())
        .map(|c| c.lines().next().unwrap_or_default().trim().to_string())
        .unwrap_or_default();
    let _ = arg("--api-key", &args); // accepted, unused by the package
    let embeddings = args.iter().any(|a| a == "--embeddings");
    let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
    eprintln!("fake: listening on 127.0.0.1:{port}");
    if env::var("FAKE_LLAMA_HANG_IF").ok().as_deref() == Some(stem.as_str()) {
        loop {
            thread::sleep(Duration::from_secs(3600));
        }
    }
    if let Ok(ms) = env::var("FAKE_LLAMA_DIE_AFTER_MS") {
        let marker = env::var("FAKE_LLAMA_DIE_ONCE_FILE").ok();
        let skip = marker
            .as_deref()
            .map(|p| std::path::Path::new(p).exists())
            .unwrap_or(false);
        if !skip {
            let ms: u64 = ms.parse().unwrap_or(0);
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(ms));
                if let Some(p) = marker {
                    let _ = std::fs::write(p, "died");
                }
                eprintln!("fake: dying on schedule");
                process::exit(7);
            });
        }
    }
    for stream in listener.incoming() {
        if let Ok(s) = stream {
            let k = key.clone();
            thread::spawn(move || handle(s, k, embeddings));
        }
    }
}

fn respond(s: &mut TcpStream, code: u16, body: &str) {
    let status = if code == 200 { "OK" } else { "Error" };
    write!(
        s,
        "HTTP/1.1 {code} {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .ok();
}

fn sse(s: &mut TcpStream, chunks: &[&str]) {
    write!(
        s,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n"
    )
    .ok();
    let (head, tail) = chunks.split_at(chunks.len() - 1);
    for c in head {
        let line = format!("data: {c}\n\n");
        write!(s, "{:x}\r\n{}\r\n", line.len(), line).ok();
        s.flush().ok();
    }
    // Stall before the terminal chunk: a cancelled client must see an
    // open stream, not a finished one.
    if env::var("FAKE_LLAMA_HANG_STREAM").is_ok() {
        thread::sleep(Duration::from_secs(3600));
    }
    for c in tail {
        let line = format!("data: {c}\n\n");
        write!(s, "{:x}\r\n{}\r\n", line.len(), line).ok();
        s.flush().ok();
    }
    let done = "data: [DONE]\n\n";
    write!(s, "{:x}\r\n{}\r\n0\r\n\r\n", done.len(), done).ok();
    s.flush().ok();
}

fn handle(mut s: TcpStream, key: String, embeddings: bool) {
    let mut r = BufReader::new(s.try_clone().unwrap());
    let mut req_line = String::new();
    if r.read_line(&mut req_line).unwrap_or(0) == 0 {
        return;
    }
    let mut headers = String::new();
    let mut len = 0usize;
    let mut auth = String::new();
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
            break;
        }
        headers.push_str(&line);
        let lower = line.to_lowercase();
        if lower.starts_with("content-length:") {
            len = lower[15..].trim().parse().unwrap_or(0);
        }
        if lower.starts_with("authorization:") {
            auth = line[14..].trim().to_string();
        }
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).ok();
    let _ = headers;
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    if path == "/health" {
        respond(&mut s, 200, "{\"status\":\"ok\"}");
        return;
    }
    if let Ok(p) = env::var("FAKE_LLAMA_RECORD_AUTH") {
        use std::io::Write as _;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
            writeln!(f, "{method} {path} auth={auth}").ok();
        }
    }
    let want = format!("Bearer {key}");
    if auth != want {
        respond(&mut s, 401, "{\"error\":\"unauthorized\"}");
        return;
    }
    match (method, path) {
        ("POST", "/completion") => sse(
            &mut s,
            &[
                "{\"content\":\"Hel\",\"stop\":false}",
                "{\"content\":\"lo\",\"stop\":false}",
                "{\"content\":\"\",\"stop\":true}",
            ],
        ),
        ("POST", "/v1/chat/completions") => sse(
            &mut s,
            &[
                "{\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}",
                "{\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hel\"}}]}",
                "{\"choices\":[{\"index\":0,\"delta\":{\"content\":\"lo\"}}]}",
                "{\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}",
            ],
        ),
        ("POST", "/embedding") => {
            if !embeddings {
                respond(
                    &mut s,
                    404,
                    "{\"error\":{\"message\":\"embedding disabled\"}}",
                );
                return;
            }
            // count items in the "content" array (bodies are small and
            // test-controlled): separators between the outer brackets.
            let text = String::from_utf8_lossy(&body);
            let inner = text
                .split_once('[')
                .and_then(|(_, t)| t.split_once(']'))
                .map(|(i, _)| i)
                .unwrap_or("");
            let n = if inner.trim().is_empty() {
                1
            } else {
                inner.matches("\",\"").count() + 1
            };
            let vecs: Vec<String> = (0..n)
                .map(|i| format!("[{}.0,{}.1]", i, i))
                .collect();
            respond(&mut s, 200, &format!("{{\"embedding\":[{}]}}", vecs.join(",")));
        }
        _ => respond(&mut s, 404, "{\"error\":{\"message\":\"nope\"}}"),
    }
}
