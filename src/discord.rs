//! Optional Discord login: the browser talks to the server, the server redirects to a
//! loopback port here with a one-time code, and the hub trades that code for a token.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ring::rand::{SecureRandom, SystemRandom};
use serde_json::json;

use crate::mods;

pub const CRED_TARGET: &str = "AUBLst Hub/Discord-Anmeldung";

const TIMEOUT: Duration = Duration::from_secs(300);
const FAILED: &str = "Die Anmeldung hat nicht geklappt. Bitte noch einmal versuchen.";

pub struct Login {
    pub token: String,
    pub name: String,
}

pub fn start_url(server: &str, port: u16, hub_state: &str, join: bool) -> String {
    let base = server.replace("adapter.php/v1", "discord.php/start");
    format!("{base}?port={port}&hub_state={hub_state}&join={}", u8::from(join))
}

/// `None`: not our callback (favicon and the like). Otherwise the code or the reason it failed.
pub fn parse_callback(request_line: &str, hub_state: &str) -> Option<Result<String, String>> {
    let mut parts = request_line.split_whitespace();
    let query = match (parts.next(), parts.next()) {
        (Some("GET"), Some(target)) => target.strip_prefix("/callback?")?,
        _ => return None,
    };
    let param = |name: &str| query.split('&').find_map(|p| p.strip_prefix(name)?.strip_prefix('='));
    // The state ties the redirect to the login this hub started; anything else is a stray request.
    if param("hub_state") != Some(hub_state) {
        return Some(Err(FAILED.into()));
    }
    match (param("error"), param("code")) {
        (Some("denied"), _) => Some(Err("Anmeldung im Browser abgebrochen.".into())),
        (Some(_), _) => Some(Err(FAILED.into())),
        (None, Some(code)) if code.len() == 64 && code.bytes().all(|b| b.is_ascii_hexdigit()) => Some(Ok(code.into())),
        _ => Some(Err(FAILED.into())),
    }
}

fn reply(mut conn: TcpStream, status: &str, body: &str) {
    let head = format!("HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
    let _ = conn.write_all(head.as_bytes()).and_then(|_| conn.write_all(body.as_bytes()));
}

fn page(text: &str) -> String {
    format!("<!DOCTYPE html><html lang=\"de\"><head><meta charset=\"utf-8\"><title>AUBPlusHub</title></head><body><p>{text}</p></body></html>")
}

pub fn wait_for_code(listener: &TcpListener, hub_state: &str, deadline: Instant, cancel: &AtomicBool) -> Result<String, String> {
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("Anmeldung abgebrochen.".into());
        }
        if Instant::now() >= deadline {
            return Err("Keine Antwort aus dem Browser, Anmeldung beendet.".into());
        }
        let Ok((conn, _)) = listener.accept() else {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        // An accepted socket may inherit the listener's non-blocking mode.
        if conn.set_nonblocking(false).and_then(|_| conn.set_read_timeout(Some(Duration::from_secs(2)))).is_err() {
            continue;
        }
        let mut line = String::new();
        // A browser may open a connection and say nothing; the timeout lets it go.
        if BufReader::new((&conn).take(4096)).read_line(&mut line).is_err() {
            continue;
        }
        match parse_callback(&line, hub_state) {
            None => reply(conn, "404 Not Found", &page("Nicht gefunden.")),
            Some(Ok(code)) => {
                reply(conn, "200 OK", &page("Du kannst dieses Fenster schließen und zum Hub zurückkehren."));
                return Ok(code);
            }
            Some(Err(text)) => {
                reply(conn, "200 OK", &page(&text));
                return Err(text);
            }
        }
    }
}

/// Opens the browser at the server's login and trades the one-time code for a token.
pub fn login(server: &str, join: bool, cancel: Arc<AtomicBool>, open: fn(&str) -> bool) -> Result<Login, String> {
    let mut raw = [0u8; 16];
    SystemRandom::new().fill(&mut raw).map_err(|_| "Kein Zufall verfügbar.".to_string())?;
    let hub_state = mods::hex(&raw);
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("Anmeldung nicht möglich: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    if !open(&start_url(server, port, &hub_state, join)) {
        return Err("Der Browser ließ sich nicht öffnen.".into());
    }
    let code = wait_for_code(&listener, &hub_state, Instant::now() + TIMEOUT, &cancel)?;
    let http = mods::agent(Duration::from_secs(15));
    // No server text in the errors: they could echo what was sent.
    let mut res = http
        .post(&format!("{server}/hub/login"))
        .header("User-Agent", "AUBLstHub")
        .send_json(json!({ "code": code }))
        .map_err(|e| format!("Anmeldung nicht möglich: {e}"))?;
    match res.status().as_u16() {
        200 => {}
        401 => return Err("Die Anmeldung ist abgelaufen. Bitte noch einmal versuchen.".into()),
        s => return Err(format!("Server antwortet {s}")),
    }
    let body: serde_json::Value = res.body_mut().read_json().map_err(|_| FAILED.to_string())?;
    match (body["token"].as_str(), body["name"].as_str()) {
        (Some(token), Some(name)) if !token.is_empty() => Ok(Login { token: token.into(), name: name.into() }),
        _ => Err(FAILED.into()),
    }
}

/// Ends the login on the server; the caller forgets the token either way.
pub fn logout(server: &str, token: &str) {
    let _ = mods::agent(Duration::from_secs(10)).post(&format!("{server}/hub/logout")).header("User-Agent", "AUBLstHub").send_json(json!({ "token": token }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_callback_gives_the_code_only_for_our_state() {
        let s = "0123456789abcdef0123456789abcdef";
        let code = "a".repeat(64);
        assert_eq!(parse_callback(&format!("GET /callback?hub_state={s}&code={code} HTTP/1.1"), s), Some(Ok(code.clone())));
        assert_eq!(parse_callback(&format!("GET /callback?code={code}&hub_state={s} HTTP/1.1"), s), Some(Ok(code)));
        assert!(matches!(parse_callback(&format!("GET /callback?hub_state={s}&error=denied HTTP/1.1"), s), Some(Err(e)) if e == "Anmeldung im Browser abgebrochen."));
        assert!(matches!(parse_callback(&format!("GET /callback?hub_state={s}&error=failed HTTP/1.1"), s), Some(Err(_))));
        assert!(matches!(parse_callback("GET /callback?hub_state=ffff&code=aa HTTP/1.1", s), Some(Err(_))));
        assert_eq!(parse_callback("GET /favicon.ico HTTP/1.1", s), None);
        assert!(matches!(parse_callback(&format!("GET /callback?hub_state={s}&code=zz HTTP/1.1"), s), Some(Err(_))), "code must be 64 hex");
    }

    #[test]
    fn the_start_url_points_at_the_server_login() {
        let url = start_url("https://game.aublst.de/backend/adapter.php/v1", 50123, "ab", true);
        assert_eq!(url, "https://game.aublst.de/backend/discord.php/start?port=50123&hub_state=ab&join=1");
    }

    #[test]
    fn waiting_skips_other_requests_and_stops_on_cancel() {
        use std::io::{Read, Write};
        let s = "0123456789abcdef0123456789abcdef";
        let code = "b".repeat(64);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let sent = code.clone();
        let browser = std::thread::spawn(move || {
            let mut replies = Vec::new();
            for path in ["/favicon.ico".to_string(), format!("/callback?hub_state={s}&code={sent}")] {
                let mut conn = std::net::TcpStream::connect(addr).unwrap();
                write!(conn, "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
                let mut reply = String::new();
                conn.read_to_string(&mut reply).unwrap();
                replies.push(reply);
            }
            replies
        });
        let cancel = AtomicBool::new(false);
        let got = wait_for_code(&listener, s, Instant::now() + Duration::from_secs(10), &cancel);
        assert_eq!(got, Ok(code));
        let replies = browser.join().unwrap();
        assert!(replies[0].starts_with("HTTP/1.1 404"), "{}", replies[0]);
        assert!(replies[1].starts_with("HTTP/1.1 200") && replies[1].contains("Du kannst dieses Fenster schließen und zum Hub zurückkehren."), "{}", replies[1]);

        let cancel = AtomicBool::new(true);
        let started = Instant::now();
        assert!(wait_for_code(&listener, s, Instant::now() + Duration::from_secs(10), &cancel).is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
