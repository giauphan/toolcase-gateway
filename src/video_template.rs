use std::io::Write;
use std::net::TcpStream;

pub fn handle_muse_config_page(client: &mut TcpStream) -> std::io::Result<()> {
    let html = include_str!("../assets/muse-config.html");
    write!(
        client,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        html.len(),
        html
    )?;
    client.flush()
}

pub fn handle_muse_accounts_page(client: &mut TcpStream) -> std::io::Result<()> {
    let html = include_str!("../assets/muse-accounts.html");
    write!(
        client,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-cache, no-store, must-revalidate\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'self'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data:; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        html.len(),
        html
    )?;
    client.flush()
}

pub fn handle_video_template_page(client: &mut TcpStream) -> std::io::Result<()> {
    handle_video_template_page_with_method(client, "GET")
}

pub fn handle_video_template_page_with_method(
    client: &mut TcpStream,
    method: &str,
) -> std::io::Result<()> {
    let html = include_str!("../assets/video-template.html");
    if method.eq_ignore_ascii_case("head") {
        write!(
            client,
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            html.len()
        )?;
    } else {
        write!(
            client,
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            html.len(),
            html
        )?;
    }
    client.flush()
}

pub fn handle_image_template_page(client: &mut TcpStream) -> std::io::Result<()> {
    handle_image_template_page_with_method(client, "GET")
}

pub fn handle_image_template_page_with_method(
    client: &mut TcpStream,
    method: &str,
) -> std::io::Result<()> {
    let html = include_str!("../assets/image-template.html");
    if method.eq_ignore_ascii_case("head") {
        write!(
            client,
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            html.len()
        )?;
    } else {
        write!(
            client,
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            html.len(),
            html
        )?;
    }
    client.flush()
}
