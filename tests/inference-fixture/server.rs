use std::{
    env,
    fs::{self, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    thread,
    time::Duration,
};

unsafe extern "C" {
    fn geteuid() -> u32;
    fn getegid() -> u32;
}

fn main() -> io::Result<()> {
    // The test fixture enforces the same non-root identity as production images.
    if unsafe { geteuid() } != 65_532 || unsafe { getegid() } != 65_532 {
        return Err(io::Error::other("fixture must run as UID/GID 65532"));
    }

    let model_path = env::var("QWARK_MODEL_PATH")
        .map_err(|_| io::Error::other("QWARK_MODEL_PATH is missing"))?;
    let metadata = fs::metadata(&model_path)?;
    if !metadata.is_file() || metadata.len() < 24 {
        return Err(io::Error::other("mounted model fixture is missing or invalid"));
    }
    if OpenOptions::new().write(true).open(&model_path).is_ok() {
        return Err(io::Error::other("model mount must be read-only"));
    }

    let listener = TcpListener::bind("127.0.0.1:8080")?;
    for incoming in listener.incoming() {
        match incoming {
            Ok(stream) => {
                thread::spawn(move || {
                    if let Err(error) = handle(stream) {
                        eprintln!("fixture request failed: {error}");
                    }
                });
            }
            Err(error) => eprintln!("fixture accept failed: {error}"),
        }
    }
    Ok(())
}

fn handle(mut stream: TcpStream) -> io::Result<()> {
    let cloned = stream.try_clone()?;
    let mut reader = BufReader::new(cloned);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let mut request = request_line.split_whitespace();
    let method = request.next().unwrap_or_default();
    let path = request.next().unwrap_or_default();

    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        if line.len() > 8 * 1024 {
            return write_response(&mut stream, "431 Request Header Fields Too Large", "text/plain", b"header too large");
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse().unwrap_or(usize::MAX);
        }
    }

    if content_length > 64 * 1024 {
        return write_response(&mut stream, "413 Content Too Large", "text/plain", b"body too large");
    }
    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body)?;

    match (method, path) {
        ("GET", "/health") => {
            let model_path = env::var("QWARK_MODEL_PATH").unwrap_or_default();
            let ready = Path::new(&model_path).is_file()
                && unsafe { geteuid() } == 65_532
                && unsafe { getegid() } == 65_532
                && OpenOptions::new().write(true).open(&model_path).is_err();
            if ready {
                write_response(&mut stream, "200 OK", "application/json", br#"{"status":"ok"}"#)
            } else {
                write_response(&mut stream, "503 Service Unavailable", "application/json", br#"{"status":"not_ready"}"#)
            }
        }
        ("POST", "/v1/chat/completions") => {
            let request_body = String::from_utf8_lossy(&body);
            if request_body.contains("\"slow_stream\":true") {
                write_slow_streaming_response(&mut stream)
            } else if request_body.contains("\"stream\":true") {
                write_streaming_response(&mut stream)
            } else {
                write_response(
                    &mut stream,
                    "200 OK",
                    "application/json",
                    br#"{"choices":[{"message":{"role":"assistant","content":"Qwark fixture"}}]}"#,
                )
            }
        }
        _ => write_response(&mut stream, "404 Not Found", "text/plain", b"not found"),
    }
}

fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)?;
    stream.flush()
}

fn write_streaming_response(stream: &mut TcpStream) -> io::Result<()> {
    let events: [&[u8]; 3] = [
        b"data: {\"choices\":[{\"delta\":{\"content\":\"Qwark\"}}]}\n\n",
        b"data: {\"choices\":[{\"delta\":{\"content\":\" fixture\"}}]}\n\n",
        b"data: [DONE]\n\n",
    ];
    let content_length: usize = events.iter().map(|event| event.len()).sum();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nContent-Length: {content_length}\r\nConnection: close\r\n\r\n"
    )?;
    for event in events {
        stream.write_all(event)?;
        stream.flush()?;
        // Deliberately separate SSE events to exercise incremental stream parsing.
        thread::sleep(Duration::from_millis(25));
    }
    Ok(())
}

fn write_slow_streaming_response(stream: &mut TcpStream) -> io::Result<()> {
    const EVENT: &[u8] = b"data: {\"choices\":[{\"delta\":{\"content\":\"still working\"}}]}\n\n";
    const EVENT_COUNT: usize = 40;
    let content_length = EVENT.len() * EVENT_COUNT;
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nContent-Length: {content_length}\r\nConnection: close\r\n\r\n"
    )?;
    for _ in 0..EVENT_COUNT {
        stream.write_all(EVENT)?;
        stream.flush()?;
        thread::sleep(Duration::from_millis(250));
    }
    Ok(())
}
