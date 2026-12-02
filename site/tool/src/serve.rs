//! `site serve`: a small static server that resolves clean URLs like GitHub
//! Pages and Vercel do.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    path::{Component, Path},
    thread,
};

use anyhow::{Context, Result, ensure};

use crate::html::resolve;

/// Serves `dir` on 127.0.0.1:`port` under the URL path `base`, until killed.
pub(crate) fn run(dir: &Path, port: u16, base: &str) -> Result<()> {
    ensure!(
        dir.join("index.html").is_file(),
        "{} has no index.html; run `site build` first",
        dir.display()
    );
    let listener = TcpListener::bind(("127.0.0.1", port)).with_context(|| {
        format!("cannot listen on 127.0.0.1:{port}. Another server may hold it: `ss -ltnp 'sport = :{port}'`")
    })?;
    println!("serving {} on http://127.0.0.1:{port}{base}", dir.display());
    for stream in listener.incoming() {
        let (dir, base) = (dir.to_path_buf(), base.to_string());
        let Ok(stream) = stream else { continue };
        thread::spawn(move || {
            if let Err(err) = respond(stream, &dir, &base) {
                eprintln!("serve: {err:#}");
            }
        });
    }
    Ok(())
}

fn respond(mut stream: TcpStream, dir: &Path, base: &str) -> Result<()> {
    let mut reader = BufReader::new(&stream);
    let mut request = String::new();
    reader.read_line(&mut request)?;
    // Reads the headers to the empty line, so the client sees a clean close.
    let mut line = String::new();
    while reader.read_line(&mut line)? > 2 {
        line.clear();
    }
    let path = request.split_whitespace().nth(1).unwrap_or("/");
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let decoded = percent_decode(path);
    let (status, location, file) = match decoded.strip_prefix(base) {
        _ if path == "/" && base != "/" => ("302 Found", Some(base.to_string()), None),
        None => ("404 Not Found", None, None),
        Some(rel)
            if Path::new(rel)
                .components()
                .any(|c| !matches!(c, Component::Normal(_))) =>
        {
            ("404 Not Found", None, None)
        }
        Some(rel) => {
            let target = dir.join(rel);
            // A directory without its slash would break the page's relative links.
            if !rel.is_empty() && !rel.ends_with('/') && target.is_dir() {
                ("301 Moved Permanently", Some(format!("{path}/")), None)
            } else {
                match resolve(&target) {
                    Some(file) => ("200 OK", None, Some(file)),
                    None => ("404 Not Found", None, None),
                }
            }
        }
    };
    println!("{} {path}", &status[..3]);
    let (body, kind) = match &file {
        Some(file) => (fs::read(file)?, content_type(file)),
        None => (
            fs::read(dir.join("404.html")).unwrap_or_else(|_| b"not found".to_vec()),
            "text/html; charset=utf-8",
        ),
    };
    let location = location
        .map(|l| format!("Location: {l}\r\n"))
        .unwrap_or_default();
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n{location}Cache-Control: no-cache\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(&body)?;
    Ok(())
}

fn percent_decode(s: &str) -> String {
    let mut out = Vec::new();
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let hex: Vec<u8> = bytes.by_ref().take(2).collect();
            if let Some(v) = std::str::from_utf8(&hex)
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            {
                out.push(v);
                continue;
            }
            out.push(b);
            out.extend(hex);
        } else {
            out.push(b);
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
    {
        "html" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "txt" | "md" => "text/plain; charset=utf-8",
        "xml" => "application/xml",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}
