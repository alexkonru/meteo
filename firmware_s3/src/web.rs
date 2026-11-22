use alloc::format;
use alloc::string::String;
use alloc::vec;
use core::sync::atomic::{AtomicBool, Ordering};

use core_logic::config::StationConfig;
use embassy_futures::select::{select, Either};
use embassy_net::tcp::TcpSocket;
use embassy_net::Stack;
use embassy_time::{Duration, Timer};

use crate::{
    config_snapshot, notify_photos_changed, storage, uart_println, web_save_config, web_status_json,
};

const PORT: u16 = 8080;
const MAX_BODY: usize = 3 * 1024;

static PHOTO_UPLOADING: AtomicBool = AtomicBool::new(false);

struct UploadGuard;
impl Drop for UploadGuard {
    fn drop(&mut self) {
        PHOTO_UPLOADING.store(false, Ordering::Release);
    }
}

const HTML_PAGE: &[u8] = include_bytes!("config_page.html");
const HTML_PAGE_GZ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/config_page.html.gz"));

#[embassy_executor::task(pool_size = 3)]
pub async fn web_server_task(stack: Stack<'static>) -> ! {
    let mut rx_buf = vec![0u8; 1024];
    let mut tx_buf = vec![0u8; 8192];
    let mut req_buf = vec![0u8; 3584];
    loop {
        if !stack.is_config_up() {
            Timer::after(Duration::from_secs(1)).await;
            continue;
        }
        {
            let mut socket = TcpSocket::new(stack, &mut rx_buf, &mut tx_buf);
            socket.set_timeout(Some(Duration::from_secs(6)));
            let mut graceful = true;
            match socket.accept(PORT).await {
                Ok(()) => {
                    if let Err(error) = handle_request(&mut socket, stack, &mut req_buf).await {
                        if matches!(
                            error,
                            "request timeout"
                                | "connection closed"
                                | "read failed"
                                | "write timeout"
                                | "write failed"
                                | "flush failed"
                        ) {
                            graceful = false;
                            socket.abort();
                        } else {
                            uart_println(format_args!("web: request error: {}", error));
                            let _ = send_response(
                                &mut socket,
                                "400 Bad Request",
                                "application/json",
                                br#"{"ok":false,"error":"bad request"}"#,
                            )
                            .await;
                        }
                    }
                }
                Err(error) => {
                    graceful = false;
                    uart_println(format_args!("web: accept error: {:?}", error));
                }
            }
            if graceful {
                close_gracefully(&mut socket).await;
            }
        }
    }
}

async fn with_timeout<F: core::future::Future>(duration: Duration, future: F) -> Option<F::Output> {
    let mut future = core::pin::pin!(future);
    match select(future.as_mut(), Timer::after(duration)).await {
        Either::First(value) => Some(value),
        Either::Second(()) => None,
    }
}

async fn close_gracefully(socket: &mut TcpSocket<'_>) {
    socket.close();
    let _ = with_timeout(Duration::from_millis(100), async {
        let _ = socket.flush().await;
        let mut drain = [0u8; 128];
        let _ = socket.read(&mut drain).await;
    })
    .await;
}

async fn tcp_write_all(socket: &mut TcpSocket<'_>, mut data: &[u8]) -> Result<(), &'static str> {
    while !data.is_empty() {
        let written = with_timeout(Duration::from_secs(5), socket.write(data))
            .await
            .ok_or("write timeout")?
            .map_err(|_| "write failed")?;
        if written == 0 {
            return Err("write zero");
        }
        data = &data[written..];
    }
    Ok(())
}

async fn send_response(
    socket: &mut TcpSocket<'_>,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> Result<(), &'static str> {
    send_response_with_headers(socket, status, content_type, body, "").await
}

async fn send_response_with_headers(
    socket: &mut TcpSocket<'_>,
    status: &str,
    content_type: &str,
    body: &[u8],
    extra_headers: &str,
) -> Result<(), &'static str> {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n{extra_headers}\r\n",
        body.len()
    );
    tcp_write_all(socket, header.as_bytes()).await?;
    tcp_write_all(socket, body).await?;
    flush_response(socket).await?;
    uart_println(format_args!("web: response {status} {}B", body.len()));
    Ok(())
}

async fn flush_response(socket: &mut TcpSocket<'_>) -> Result<(), &'static str> {
    match with_timeout(Duration::from_secs(4), socket.flush()).await {
        Some(Ok(())) | None => Ok(()),
        Some(Err(_)) => Err("flush failed"),
    }
}

fn url_path_and_query(request: &[u8]) -> Option<(&str, &str, &'static str)> {
    let line_end = request.windows(2).position(|window| window == b"\r\n")?;
    let line = core::str::from_utf8(&request[..line_end]).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let method = match method {
        "GET" => "GET",
        "POST" => "POST",
        _ => "OTHER",
    };
    Some((path, query, method))
}

fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(v);
            }
        }
    }
    None
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = alloc::vec::Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = core::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| String::from("photo.jpg"))
}

fn json_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' | '\r' | '\t' => out.push(' '),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

fn header_value<'a>(headers: &'a [u8], name: &[u8]) -> Option<&'a str> {
    for line in headers.split(|byte| *byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some(colon) = line.iter().position(|byte| *byte == b':') else {
            continue;
        };
        let key = &line[..colon];
        if key.eq_ignore_ascii_case(name) {
            return core::str::from_utf8(&line[colon + 1..]).ok().map(str::trim);
        }
    }
    None
}

async fn read_headers(
    socket: &mut TcpSocket<'_>,
    buffer: &mut [u8],
) -> Result<(usize, usize), &'static str> {
    let mut len = 0usize;
    loop {
        if len == buffer.len() {
            return Err("headers too large");
        }
        let timeout = if len == 0 {
            Duration::from_millis(600)
        } else {
            Duration::from_secs(4)
        };
        let read = with_timeout(timeout, socket.read(&mut buffer[len..]))
            .await
            .ok_or("request timeout")?
            .map_err(|_| "read failed")?;
        if read == 0 {
            return Err("connection closed");
        }
        len += read;
        if let Some(pos) = buffer[..len]
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
        {
            return Ok((pos, len));
        }
    }
}

async fn handle_request(
    socket: &mut TcpSocket<'_>,
    stack: Stack<'static>,
    buffer: &mut [u8],
) -> Result<(), &'static str> {
    let (header_end, mut total_len) = read_headers(socket, buffer).await?;
    let (path, query, method) = {
        let headers = &buffer[..header_end];
        let (path, query, method) = url_path_and_query(headers).ok_or("bad request line")?;
        (String::from(path), String::from(query), method)
    };
    let content_len = {
        let headers = &buffer[..header_end];
        header_value(headers, b"content-length")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0)
    };
    let accept_gzip = {
        let headers = &buffer[..header_end];
        header_value(headers, b"accept-encoding")
            .is_some_and(|value| value.to_ascii_lowercase().contains("gzip"))
    };
    uart_println(format_args!("web: {method} {path}"));

    match (method, path.as_str()) {
        ("GET", "/") => {
            let header = "HTTP/1.1 302 Found\r\nLocation: /config\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            tcp_write_all(socket, header.as_bytes()).await?;
            flush_response(socket).await
        }
        ("GET", "/config") => {
            let (page, encoding, extra_headers) = if accept_gzip {
                (
                    HTML_PAGE_GZ,
                    "gzip",
                    "Content-Encoding: gzip\r\nVary: Accept-Encoding\r\n",
                )
            } else {
                (HTML_PAGE, "plain", "Vary: Accept-Encoding\r\n")
            };
            let result = send_response_with_headers(
                socket,
                "200 OK",
                "text/html; charset=utf-8",
                page,
                extra_headers,
            )
            .await;
            match result {
                Ok(()) => uart_println(format_args!(
                    "web: GET /config -> 200 ({encoding} {}B)",
                    page.len()
                )),
                Err(error) => uart_println(format_args!("web: GET /config -> error: {error}")),
            }
            result
        }
        ("GET", "/favicon.ico") => {
            send_response(socket, "204 No Content", "image/x-icon", b"").await
        }
        ("GET", "/api/config") => {
            let config = config_snapshot();
            let json = serde_json::to_vec(&config).map_err(|_| "config encode failed")?;
            send_response(socket, "200 OK", "application/json", &json).await
        }
        ("GET", "/api/status") => {
            let json = web_status_json(stack);
            send_response(socket, "200 OK", "application/json", json.as_bytes()).await
        }
        ("POST", "/api/config") => {
            if content_len > MAX_BODY {
                return Err("body too large");
            }
            let body_start = header_end + 4;
            let body_end = body_start + content_len;
            if body_end > buffer.len() {
                return Err("body too large");
            }
            while total_len < body_end {
                let read = with_timeout(
                    Duration::from_secs(4),
                    socket.read(&mut buffer[total_len..body_end]),
                )
                .await
                .ok_or("body timeout")?
                .map_err(|_| "read failed")?;
                if read == 0 {
                    return Err("connection closed");
                }
                total_len += read;
            }
            let body = &buffer[body_start..body_end];
            let config: StationConfig = match serde_json::from_slice(body) {
                Ok(config) => config,
                Err(error) => {
                    uart_println(format_args!("web: config parse failed: {}", error));
                    return send_response(
                        socket,
                        "400 Bad Request",
                        "application/json",
                        br#"{"ok":false,"error":"invalid config json: wrong field type or missing field"}"#,
                    )
                    .await;
                }
            };
            match web_save_config(config) {
                Ok(generation) => {
                    uart_println(format_args!(
                        "web: POST /api/config saved generation={generation}"
                    ));
                    let json = format!(r#"{{"ok":true,"generation":{generation}}}"#);
                    send_response(socket, "200 OK", "application/json", json.as_bytes()).await
                }
                Err(error) => {
                    let json = format!(r#"{{"ok":false,"error":"{error}"}}"#);
                    send_response(
                        socket,
                        "400 Bad Request",
                        "application/json",
                        json.as_bytes(),
                    )
                    .await
                }
            }
        }
        ("GET", "/api/photos") => {
            let photos = storage::list_photos();
            let mut items = String::new();
            for (index, photo) in photos.iter().enumerate() {
                if index > 0 {
                    items.push(',');
                }
                items.push_str(&format!(
                    r#"{{"slot":{},"name":"{}"}}"#,
                    photo.slot,
                    json_escape(&photo.name)
                ));
            }
            let json = format!(
                r#"{{"max":{},"items":[{}]}}"#,
                storage::PHOTO_MAX_SLOTS,
                items
            );
            send_response(socket, "200 OK", "application/json", json.as_bytes()).await
        }
        ("POST", "/api/photos/delete") => {
            let delete_all = query_param(&query, "all") == Some("1");
            let delete_slot = if delete_all {
                None
            } else {
                query_param(&query, "slot").and_then(|value| value.parse::<u8>().ok())
            };
            if delete_all {
                storage::delete_all_photos().map_err(|_| "photo delete failed")?;
            } else if let Some(slot) = delete_slot {
                storage::delete_photo(slot).map_err(|_| "photo delete failed")?;
            } else {
                return send_response(
                    socket,
                    "400 Bad Request",
                    "application/json",
                    br#"{"ok":false,"error":"invalid photo slot"}"#,
                )
                .await;
            }
            notify_photos_changed();
            uart_println(format_args!(
                "web: photos deleted all={} slot={:?}",
                delete_all, delete_slot
            ));
            send_response(socket, "200 OK", "application/json", br#"{"ok":true}"#).await
        }
        ("POST", "/api/photos") => {
            if content_len != storage::PHOTO_DATA_BYTES {
                return send_response(
                    socket,
                    "400 Bad Request",
                    "application/json",
                    br#"{"ok":false,"error":"invalid photo size"}"#,
                )
                .await;
            }
            if PHOTO_UPLOADING
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return send_response(
                    socket,
                    "409 Conflict",
                    "application/json",
                    br#"{"ok":false,"error":"upload busy"}"#,
                )
                .await;
            }
            let _guard = UploadGuard;
            let Some(slot) = storage::find_free_photo_slot() else {
                return send_response(
                    socket,
                    "409 Conflict",
                    "application/json",
                    br#"{"ok":false,"error":"limit 12 reached"}"#,
                )
                .await;
            };
            let name = query_param(&query, "name")
                .map(percent_decode)
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| format!("photo_{}.jpg", slot + 1));
            storage::begin_photo_upload(slot).map_err(|_| "photo begin failed")?;

            let body_start = header_end + 4;
            if total_len < body_start {
                return Err("bad request");
            }
            let mut page = vec![0u8; 4096];
            let mut page_len = 0usize;
            let mut sector_idx = 0u16;
            let mut received = 0usize;
            let mut crc = 0xFFFF_FFFFu32;

            let initial_len = (total_len - body_start).min(storage::PHOTO_DATA_BYTES);
            let mut initial_pos = 0usize;
            while initial_pos < initial_len {
                let take = (4096 - page_len).min(initial_len - initial_pos);
                let slice = &buffer[body_start + initial_pos..body_start + initial_pos + take];
                page[page_len..page_len + take].copy_from_slice(slice);
                crc = storage::crc32_update(crc, slice);
                page_len += take;
                received += take;
                initial_pos += take;
                if page_len == 4096 {
                    storage::write_photo_data_sector(slot, sector_idx, &page)
                        .map_err(|_| "flash write failed")?;
                    sector_idx += 1;
                    page_len = 0;
                    Timer::after(Duration::from_millis(2)).await;
                }
            }
            if page_len > 0 && received == storage::PHOTO_DATA_BYTES {
                storage::write_photo_data_sector(slot, sector_idx, &page[..page_len])
                    .map_err(|_| "flash write failed")?;
                sector_idx += 1;
                page_len = 0;
                Timer::after(Duration::from_millis(2)).await;
            }

            while received < storage::PHOTO_DATA_BYTES {
                let want = (4096 - page_len).min(storage::PHOTO_DATA_BYTES - received);
                let n = with_timeout(
                    Duration::from_secs(6),
                    socket.read(&mut page[page_len..page_len + want]),
                )
                .await
                .ok_or("photo upload timeout")?
                .map_err(|_| "photo read failed")?;
                if n == 0 {
                    return Err("photo upload truncated");
                }
                crc = storage::crc32_update(crc, &page[page_len..page_len + n]);
                page_len += n;
                received += n;
                if page_len == 4096 || received == storage::PHOTO_DATA_BYTES {
                    storage::write_photo_data_sector(slot, sector_idx, &page[..page_len])
                        .map_err(|_| "flash write failed")?;
                    sector_idx += 1;
                    page_len = 0;
                    Timer::after(Duration::from_millis(2)).await;
                }
            }

            storage::commit_photo_upload(slot, !crc, &name).map_err(|_| "photo commit failed")?;
            notify_photos_changed();
            uart_println(format_args!(
                "web: photo uploaded slot={} name={}",
                slot, name
            ));
            let json = format!(r#"{{"ok":true,"slot":{slot}}}"#);
            send_response(socket, "200 OK", "application/json", json.as_bytes()).await
        }
        _ => {
            send_response(
                socket,
                "404 Not Found",
                "application/json",
                br#"{"ok":false,"error":"not found"}"#,
            )
            .await
        }
    }
}
